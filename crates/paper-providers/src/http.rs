use anyhow::Result;
use reqwest::{Client, Response, Url};
use serde_json::Value;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::{failure, rejection, FailureKind};

pub(crate) async fn connect(
    client: &Client,
    endpoint: &Url,
    key: &str,
    body: &Value,
    idle: Duration,
    cancel: &CancellationToken,
    mut refresh: Option<crate::RefreshCredential>,
) -> Result<Response> {
    let mut key = key.to_owned();
    let mut earlier_attempt_may_have_run = false;
    for attempt in 0..3 {
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(failure(FailureKind::Cancelled, "Provider cancelled")),
            response = timeout(idle, client.post(endpoint.clone())
                .bearer_auth(&key).header("accept", "text/event-stream").json(body).send()) => {
                response.map_err(|_| failure(FailureKind::IdleTimeout, "Provider connection timed out"))?
                    .map_err(|_| failure(FailureKind::Transport, "Provider connection failed"))?
            }
        };
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        if status.as_u16() == 401 && attempt < 2 {
            if let Some(refresh) = refresh.take() {
                drop(response);
                key = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(failure(FailureKind::Cancelled, "Provider cancelled")),
                    result = refresh(key) => result.map_err(|error| {
                        if earlier_attempt_may_have_run {
                            error
                        } else {
                            rejection(FailureKind::Authentication, error.to_string())
                        }
                    })?,
                };
                continue;
            }
        }
        if attempt == 2 || !(status.as_u16() == 429 || status.is_server_error()) {
            let kind = match status.as_u16() {
                401 | 403 => FailureKind::Authentication,
                429 => FailureKind::Quota,
                500..=599 => FailureKind::Transport,
                _ => FailureKind::InvalidRequest,
            };
            let request_id = response
                .headers()
                .get("x-request-id")
                .and_then(|id| id.to_str().ok())
                .filter(|id| {
                    id.starts_with("req_")
                        && id.len() <= 96
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                });
            let message = match request_id {
                Some(id) => format!("Provider returned HTTP {status} (request {id})"),
                None => format!("Provider returned HTTP {status}"),
            };
            if !earlier_attempt_may_have_run
                && matches!(
                    status.as_u16(),
                    400 | 401 | 403 | 404 | 405 | 413 | 415 | 422 | 429
                )
            {
                return Err(rejection(kind, message));
            }
            return Err(failure(kind, message));
        }
        earlier_attempt_may_have_run |= status.is_server_error();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .map(|seconds| Duration::from_secs(seconds.min(15)));
        let delay = Duration::from_millis((200 << attempt) + u64::from(rand::random::<u8>() % 100));
        drop(response);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(failure(FailureKind::Cancelled, "Provider cancelled")),
            _ = sleep(delay.max(retry_after.unwrap_or_default())) => {}
        }
    }
    unreachable!("final attempt returns")
}

pub(crate) async fn chunk(
    response: &mut Response,
    idle: Duration,
    cancel: &CancellationToken,
    eof: &'static str,
) -> Result<impl Iterator<Item = u8> + Send> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(failure(FailureKind::Cancelled, "Provider cancelled")),
        next = timeout(idle, response.chunk()) => next
            .map_err(|_| failure(FailureKind::IdleTimeout, "Provider stream idle timeout"))?
            .map_err(|_| failure(FailureKind::Transport, "Provider stream read failed"))?
            .map(|bytes| bytes.into_iter())
            .ok_or_else(|| failure(FailureKind::Incomplete, eof)),
    }
}

pub(crate) async fn models(
    client: &Client,
    endpoint: &Url,
    key: &str,
    endpoint_segments: usize,
    idle: Duration,
    plan: bool,
) -> Result<Vec<String>> {
    let mut url = endpoint.clone();
    {
        let mut path = url.path_segments_mut().expect("HTTP endpoint");
        for _ in 0..endpoint_segments {
            path.pop();
        }
        path.push("models");
    }
    let result = timeout(idle.min(Duration::from_secs(5)), async {
        let mut response = client
            .get(url)
            .bearer_auth(key)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Model catalog request failed"))?;
        anyhow::ensure!(
            response.status().is_success(),
            "Model catalog returned HTTP {}",
            response.status()
        );
        let mut body = Vec::new();
        while let Some(bytes) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Model catalog stream failed"))?
        {
            anyhow::ensure!(
                body.len() + bytes.len() <= 2 * 1024 * 1024,
                "Model catalog exceeds size limit"
            );
            body.extend_from_slice(&bytes);
        }
        let document: Value =
            serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("Invalid model catalog"))?;
        let (array, key) = if plan {
            ("models", "slug")
        } else {
            ("data", "id")
        };
        let entries = document[array]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Missing model catalog entries"))?;
        Ok(entries
            .iter()
            .filter(|entry| !plan || entry["visibility"] == "list")
            .filter_map(|entry| entry[key].as_str().map(str::to_owned))
            .collect())
    })
    .await;
    result.map_err(|_| anyhow::anyhow!("Model catalog request timed out"))?
}
