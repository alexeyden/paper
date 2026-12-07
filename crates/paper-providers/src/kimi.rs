use crate::{chat::ChatCompletions, CompletionRequest, EventStream, Provider};
use anyhow::{Context, Result};
use paper_core::{config::KimiConfig, event::QuotaWindow, route::ProviderId};
use reqwest::{Client, Url};
use serde_json::Value;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_USAGE_BYTES: usize = 1024 * 1024;

pub struct Kimi {
    inner: ChatCompletions,
    client: Client,
    usage_endpoint: Url,
    key: Option<String>,
}

impl Kimi {
    pub fn new(config: &KimiConfig, key: Option<String>) -> Result<Self> {
        let inner = ChatCompletions::new(
            ProviderId::Kimi,
            "Kimi",
            "Kimi stream ended before its final marker",
            &config.base_url,
            config.idle_timeout_secs,
            key.clone(),
        )?;
        let mut usage_endpoint =
            Url::parse(&config.base_url).map_err(|_| anyhow::anyhow!("invalid Kimi base URL"))?;
        usage_endpoint
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid Kimi base URL"))?
            .pop_if_empty()
            .push("usages");
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| anyhow::anyhow!("could not initialize Kimi HTTP client"))?;
        Ok(Self {
            inner,
            client,
            usage_endpoint,
            key,
        })
    }
}

#[async_trait::async_trait]
impl Provider for Kimi {
    async fn models(&self) -> Result<Vec<String>> {
        self.inner.models().await
    }

    async fn quota(&self) -> Result<Vec<QuotaWindow>> {
        let key = self
            .key
            .as_deref()
            .filter(|key| !key.is_empty())
            .context("Missing Kimi API key")?;
        let mut response = tokio::time::timeout(
            Duration::from_secs(5),
            self.client
                .get(self.usage_endpoint.clone())
                .bearer_auth(key)
                .send(),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Kimi usage request timed out"))?
        .map_err(|_| anyhow::anyhow!("Kimi usage request failed"))?;
        anyhow::ensure!(
            response.status().is_success(),
            "Kimi usage returned HTTP {}",
            response.status()
        );
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Kimi usage stream failed"))?
        {
            anyhow::ensure!(
                body.len() + chunk.len() <= MAX_USAGE_BYTES,
                "Kimi usage exceeds size limit"
            );
            body.extend_from_slice(&chunk);
        }
        let value: Value =
            serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("Invalid Kimi usage"))?;
        Ok(parse_usage(&value))
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream> {
        self.inner.stream(request, cancel).await
    }
}

fn parse_usage(value: &Value) -> Vec<QuotaWindow> {
    let mut windows = Vec::new();
    if let Some(usages) = value["usages"].as_object() {
        for (name, label) in [
            ("limit_5h", "5h"),
            ("limit_7d", "7d"),
            ("limit_month_total", "month"),
            ("limit_month_code", "month (code)"),
        ] {
            if let Some(window) = usages.get(name).and_then(usage_window) {
                windows.push(QuotaWindow {
                    label: label.into(),
                    ..window
                });
            }
        }
    }
    if windows.is_empty() {
        if let Some(window) = top_level_usage(&value["usage"]) {
            windows.push(window);
        }
    }
    if windows.is_empty() {
        for limit in value["limits"].as_array().into_iter().flatten() {
            if let Some(window) = limit_window(limit) {
                windows.push(window);
            }
        }
    }
    windows
}

fn usage_window(value: &Value) -> Option<QuotaWindow> {
    let ratio = number(&value["used_ratio"])?;
    Some(QuotaWindow {
        label: String::new(),
        used_percent: (ratio * 100.0).clamp(0.0, 100.0),
        resets_at: timestamp(&value["reset_time"]),
    })
}

fn top_level_usage(value: &Value) -> Option<QuotaWindow> {
    let limit = number(&value["limit"])?;
    let used = number(&value["used"])?;
    if limit <= 0.0 {
        return None;
    }
    Some(QuotaWindow {
        label: "limit".into(),
        used_percent: (used / limit * 100.0).clamp(0.0, 100.0),
        resets_at: timestamp(&value["resetTime"]).or_else(|| timestamp(&value["reset_time"])),
    })
}

fn limit_window(value: &Value) -> Option<QuotaWindow> {
    let window = &value["window"];
    let duration = number(&window["duration"])? as u64;
    let unit = window["timeUnit"].as_str().unwrap_or_default();
    let label = match unit {
        "TIME_UNIT_MINUTE" if duration % 60 == 0 => format!("{}h", duration / 60),
        "TIME_UNIT_MINUTE" => format!("{duration}m"),
        "TIME_UNIT_HOUR" => format!("{duration}h"),
        "TIME_UNIT_DAY" => format!("{duration}d"),
        _ => "limit".into(),
    };
    Some(QuotaWindow {
        label,
        used_percent: top_level_usage(&value["detail"])?.used_percent,
        resets_at: timestamp(&value["detail"]["resetTime"])
            .or_else(|| timestamp(&value["detail"]["reset_time"])),
    })
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|value| value.is_finite())
}

fn timestamp(value: &Value) -> Option<i64> {
    if let Some(text) = value.as_str() {
        return chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|time| time.timestamp());
    }
    let value = value.as_i64()?;
    Some(if value > 10_000_000_000 {
        value / 1000
    } else {
        value
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_usage_windows_from_ratios() {
        let windows = parse_usage(&json!({
            "usages": {
                "limit_5h": {"used_ratio": 0.25, "reset_time": "2026-12-07T15:00:00Z"},
                "limit_7d": {"used_ratio": "0.5", "reset_time": 1797000000},
                "limit_month_total": {"used_ratio": 1.5}
            }
        }));
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].label, "5h");
        assert_eq!(windows[0].used_percent, 25.0);
        assert_eq!(
            windows[0].resets_at,
            chrono::DateTime::parse_from_rfc3339("2026-12-07T15:00:00Z")
                .ok()
                .map(|time| time.timestamp())
        );
        assert_eq!(windows[1].label, "7d");
        assert_eq!(windows[1].used_percent, 50.0);
        assert_eq!(windows[1].resets_at, Some(1_797_000_000));
        assert_eq!(windows[2].used_percent, 100.0);
    }

    #[test]
    fn falls_back_to_legacy_usage_and_limits_shapes() {
        let windows = parse_usage(&json!({
            "usage": {"limit": "100", "used": "33", "resetTime": "2026-12-08T00:00:00Z"}
        }));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label, "limit");
        assert_eq!(windows[0].used_percent, 33.0);
        let windows = parse_usage(&json!({
            "limits": [{
                "window": {"duration": 300, "timeUnit": "TIME_UNIT_MINUTE"},
                "detail": {"limit": "100", "used": "0"}
            }]
        }));
        assert_eq!(windows[0].label, "5h");
        assert_eq!(windows[0].used_percent, 0.0);
    }
}
