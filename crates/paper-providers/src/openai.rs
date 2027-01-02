use crate::{
    failure, http, schema, sse::Sse, CompletionRequest, EventStream, FailureKind, Message,
    Provider, ProviderEvent, StopReason,
};
use anyhow::{ensure, Context, Result};
use paper_core::{config::OpenAiConfig, event::Usage, ids::ToolCallId, tool::ToolCall};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub struct OpenAi {
    client: Client,
    endpoint: Url,
    key: String,
    idle: Duration,
    plan: bool,
}

impl OpenAi {
    pub fn new(config: &OpenAiConfig, key: String) -> Result<Self> {
        Self::build(&config.base_url, config.idle_timeout_secs, key, false)
    }

    pub fn plan(key: String, idle_secs: u64) -> Result<Self> {
        Self::build("https://api.openai.com/v1", idle_secs, key, true)
    }

    fn build(base_url: &str, idle_secs: u64, key: String, plan: bool) -> Result<Self> {
        let mut endpoint =
            Url::parse(base_url).map_err(|_| anyhow::anyhow!("Invalid OpenAI base URL"))?;
        ensure!(
            (endpoint.scheme() == "https"
                || (endpoint.scheme() == "http"
                    && matches!(
                        endpoint.host_str(),
                        Some("127.0.0.1" | "localhost" | "[::1]")
                    )))
                && endpoint.host().is_some()
                && endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.query().is_none()
                && endpoint.fragment().is_none(),
            "OpenAI base URL must use HTTPS or loopback HTTP"
        );
        endpoint
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid OpenAI base URL"))?
            .pop_if_empty()
            .push("responses");
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            endpoint,
            key,
            idle: Duration::from_secs(idle_secs),
            plan,
        })
    }
}

fn wire_input(history: &[Message], model: &str, plan: bool) -> Vec<Value> {
    let mut input = Vec::new();
    for message in history {
        match message {
            Message::User(text) => input.push(json!({"role":"user","content":text})),
            Message::UserImages { text, images } => {
                let mut content = vec![json!({"type":"input_text","text":text})];
                content.extend(
                    images
                        .iter()
                        .map(|image| json!({"type":"input_image","image_url":image.0.as_ref()})),
                );
                input.push(json!({"role":"user","content":content}));
            }
            Message::Assistant {
                text,
                calls,
                replay,
                ..
            } => {
                if let Some(replay) = replay.as_ref().filter(|replay| {
                    replay.model == model && replay.version == 1 && replay.plan == plan
                }) {
                    input.extend(replay.items.iter().cloned());
                } else {
                    if !text.is_empty() {
                        input.push(json!({"role":"assistant","content":text}));
                    }
                    input.extend(calls.iter().map(|call| {
                        let mut item = json!({
                            "type":"function_call","call_id":call.id,
                            "name":schema::wire_name(&call.name),"arguments":call.arguments,
                        });
                        if plan {
                            item["namespace"] = json!("paper");
                        }
                        item
                    }));
                }
            }
            Message::Tool { call, result } => {
                let output = match &result.image {
                    Some(image) => json!([{"type":"input_image","image_url":image.0.as_ref()}]),
                    None => Value::String(
                        serde_json::to_string(result).expect("serializable tool result"),
                    ),
                };
                input
                    .push(json!({"type":"function_call_output","call_id":call.id,"output":output}));
            }
        }
    }
    input
}

#[async_trait::async_trait]
impl Provider for OpenAi {
    async fn models(&self) -> Result<Vec<String>> {
        http::models(
            &self.client,
            &self.endpoint,
            &self.key,
            1,
            self.idle,
            self.plan,
        )
        .await
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream> {
        self.stream_with_refresh(request, cancel, None).await
    }
}

impl OpenAi {
    pub async fn stream_with_refresh(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
        refresh: Option<crate::RefreshCredential>,
    ) -> Result<EventStream> {
        let names: HashMap<_, _> = request
            .tools
            .iter()
            .map(|tool| (schema::wire_name(tool.name), tool.name))
            .collect();
        ensure!(
            names.len() == request.tools.len(),
            "Duplicate OpenAI tool name"
        );
        let body = request_body(&request, self.plan)?;
        let mut response = http::connect(
            &self.client,
            &self.endpoint,
            &self.key,
            &body,
            self.idle,
            &cancel,
            refresh,
        )
        .await?;
        let rate_limit = rate_limit_snapshot(response.headers());
        let idle = self.idle;
        let plan = self.plan;
        Ok(Box::pin(async_stream::try_stream! {
            if let Some(snapshot) = rate_limit {
                yield ProviderEvent::RateLimit(snapshot);
            }
            let mut sse = Sse::default();
            loop {
                let chunk = http::chunk(&mut response, idle, &cancel, "OpenAI stream ended before completion").await?;
                for byte in chunk {
                    let Some(data) = sse.push(byte)? else { continue };
                    let frame: Value = serde_json::from_slice(&data)
                        .map_err(|_| failure(FailureKind::Incomplete, "Invalid OpenAI stream frame"))?;
                    match frame["type"].as_str() {
                        Some("response.output_text.delta") | Some("response.reasoning_summary_text.delta") => {
                            let delta = frame["delta"].as_str()
                                .context("Missing OpenAI text delta")?.to_owned();
                            if frame["type"] == "response.output_text.delta" {
                                yield ProviderEvent::TextDelta(delta);
                            } else {
                                yield ProviderEvent::ReasoningDelta(delta);
                            }
                        }
                        Some("response.completed") => {
                            let response = &frame["response"];
                            if let Some(usage) = usage(response)? {
                                yield ProviderEvent::Usage(usage);
                            }
                            let (calls, items) = completed(response, &names).map_err(|error| {
                                if error.is::<crate::Failure>() { error }
                                else { failure(FailureKind::Incomplete, error.to_string()) }
                            })?;
                            let stop = if calls.is_empty() { StopReason::Stop } else { StopReason::ToolCalls };
                            yield ProviderEvent::Replay(paper_core::event::OpenAiReplay {
                                version: 1, model: request.model.clone(), plan, account: None, items,
                            });
                            for call in calls {
                                yield ProviderEvent::ToolCall(call);
                            }
                            yield ProviderEvent::Done(stop);
                            return;
                        }
                        Some("response.incomplete") => {
                            if let Some(usage) = usage(&frame["response"])? {
                                yield ProviderEvent::Usage(usage);
                            }
                            let reason = match frame["response"]["incomplete_details"]["reason"].as_str() {
                                Some("max_output_tokens") => "OpenAI reached the output token limit",
                                Some("content_filter") => "OpenAI stopped output due to content filtering",
                                _ => "OpenAI reported incomplete output",
                            };
                            Err(failure(FailureKind::Incomplete, reason))?;
                        }
                        Some("response.failed" | "error") => {
                            if let Some(usage) = usage(&frame["response"])? {
                                yield ProviderEvent::Usage(usage);
                            }
                            let code = frame["response"]["error"]["code"].as_str().or_else(|| frame["code"].as_str());
                            let error = match code {
                                Some("subscription_sharing_usage_limit_exceeded" | "subscription_sharing_usage_unavailable" | "unavailable") =>
                                    failure(FailureKind::PlanLimit, "ChatGPT plan usage is exhausted or unavailable"),
                                Some("rate_limit_exceeded" | "insufficient_quota") =>
                                    failure(FailureKind::Quota, "OpenAI reported a usage limit"),
                                _ => failure(FailureKind::Transport, "OpenAI reported a stream error"),
                            };
                            Err(error)?;
                        }
                        // The terminal response contains complete, ordered items, including
                        // interleaved function arguments. Partial items need no separate buffer.
                        _ => {}
                    }
                }
            }
        }))
    }
}

fn request_body(request: &CompletionRequest, plan: bool) -> Result<Value> {
    let mut tools: Vec<_> = schema::tools(&request.tools)?
        .into_iter()
        .map(|mut tool| {
            let mut function = tool["function"].take();
            function["type"] = json!("function");
            function["strict"] = json!(false);
            function
        })
        .collect();
    if plan && !tools.is_empty() {
        tools = vec![json!({"type":"namespace", "name":"paper",
                "description":"Paper tools for the local workspace and session", "tools": tools})];
    }
    let model = request
        .model
        .strip_prefix("openai/")
        .unwrap_or(&request.model);
    let mut body = json!({
        "model":model, "instructions":request.instructions,
        "input":wire_input(&request.history, &request.model, plan), "tools":tools,
        "stream":true, "store":false, "include":["reasoning.encrypted_content"],
    });
    if let Some(effort) = request.effort.and_then(paper_core::route::Effort::explicit) {
        body["reasoning"] = json!({"effort": effort.name()});
    }
    if let Some(key) = request.cache_key.as_deref().filter(|key| !key.is_empty()) {
        body["prompt_cache_key"] = json!(key);
    }
    Ok(body)
}

fn header_number(headers: &reqwest::header::HeaderMap, name: &str) -> Option<f64> {
    headers
        .get(name)?
        .to_str()
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn header_integer(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u64> {
    header_number(headers, name).map(|value| value as u64)
}

fn rate_limit_snapshot(
    headers: &reqwest::header::HeaderMap,
) -> Option<paper_core::event::RateLimitSnapshot> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    let snapshot = |prefix: &str| {
        let used_percent = header_number(headers, &format!("{prefix}-used-percent"))?;
        let window_minutes = header_integer(headers, &format!("{prefix}-window-minutes"))?;
        let resets_at = header_integer(headers, &format!("{prefix}-reset-at"))
            .map(|value| value as i64)
            .or_else(|| {
                header_integer(headers, &format!("{prefix}-reset-after-seconds"))
                    .map(|seconds| now.saturating_add(seconds as i64))
            });
        Some(paper_core::event::RateLimitSnapshot {
            used_percent,
            window_minutes,
            short_window: None,
            resets_at,
        })
    };
    let primary = snapshot("x-codex-primary");
    let secondary = snapshot("x-codex-secondary");
    match (primary, secondary) {
        (Some(primary), Some(secondary)) => {
            let (mut long, short) = if secondary.window_minutes > primary.window_minutes {
                (secondary, primary)
            } else {
                (primary, secondary)
            };
            if short.window_minutes == 300 && long.window_minutes != 300 {
                long.short_window = Some(paper_core::event::QuotaWindow {
                    label: "5h".into(),
                    used_percent: short.used_percent,
                    resets_at: short.resets_at,
                });
            }
            Some(long)
        }
        (primary, None) => primary,
        (None, secondary) => secondary,
    }
}

fn usage(response: &Value) -> Result<Option<Usage>> {
    let value = &response["usage"];
    if value.is_null() {
        return Ok(None);
    }
    let tokens = |key: &str| value[key].as_u64().context("Invalid OpenAI usage");
    Ok(Some(Usage {
        prompt_tokens: tokens("input_tokens")?,
        completion_tokens: tokens("output_tokens")?,
        total_tokens: tokens("total_tokens")?,
        cached_input_tokens: value["input_tokens_details"]["cached_tokens"].as_u64(),
        ..Usage::default()
    }))
}

fn completed(
    response: &Value,
    names: &HashMap<String, &str>,
) -> Result<(Vec<ToolCall>, Vec<Value>)> {
    ensure!(
        response["status"] == "completed",
        "Invalid OpenAI completion status"
    );
    let items = response["output"]
        .as_array()
        .context("Missing OpenAI output")?;
    ensure!(items.len() <= 128, "Too many OpenAI output items");
    let mut calls = Vec::new();
    let mut item_ids = HashSet::new();
    let mut call_ids = HashSet::new();
    for item in items {
        let id = item["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("Missing OpenAI output item ID")?;
        ensure!(item_ids.insert(id), "Duplicate OpenAI output item ID");
        match item["type"].as_str() {
            Some("function_call") => {
                ensure!(
                    item["status"].is_null() || item["status"] == "completed",
                    "Incomplete OpenAI function call"
                );
                let id = item["call_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .context("Missing OpenAI call ID")?;
                ensure!(call_ids.insert(id), "Duplicate OpenAI call ID");
                let name = item["name"]
                    .as_str()
                    .and_then(|name| names.get(name))
                    .context("Unknown OpenAI function")?;
                let arguments = item["arguments"]
                    .as_str()
                    .context("Missing OpenAI function arguments")?;
                ensure!(
                    serde_json::from_str::<Value>(arguments).is_ok_and(|value| value.is_object()),
                    "Malformed OpenAI function arguments"
                );
                calls.push(ToolCall {
                    id: ToolCallId(id.into()),
                    name: (*name).into(),
                    arguments: arguments.into(),
                });
            }
            Some("message") => {
                let content = item["content"]
                    .as_array()
                    .context("Invalid OpenAI message content")?;
                if content.iter().any(|part| part["type"] == "refusal") {
                    return Err(failure(FailureKind::Refusal, "OpenAI refused the request"));
                }
            }
            Some("reasoning") => {}
            _ => anyhow::bail!("Unsupported OpenAI output item"),
        }
    }
    Ok((calls, items.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use paper_core::tool::ToolDefinition;

    #[test]
    fn key_and_plan_use_distinct_tool_shapes_without_requiring_optional_fields() {
        let request = CompletionRequest {
            instructions: "Use workspace tools".into(),
            model: "openai/gpt-fixture".into(),
            history: vec![Message::User("Ask".into())],
            effort: None,
            cache_key: None,
            tools: vec![ToolDefinition {
                name: "ask.user",
                description: "Ask a question",
                parameters: json!({"type":"object","properties":{
                    "questions":{"type":"array","items":{"type":"object","properties":{
                        "prompt":{"type":"string"},
                        "choices":{"type":"array","items":{"type":"string"}}
                    },"required":["prompt"]}}
                },"required":["questions"]}),
            }],
        };
        let key = request_body(&request, false).unwrap();
        let plan = request_body(&request, true).unwrap();
        assert_eq!(key["input"], plan["input"]);
        assert_eq!(plan["tools"][0]["type"], "namespace");
        assert_eq!(plan["tools"][0]["tools"][0], key["tools"][0]);
        let tool = &key["tools"][0];
        assert_eq!(tool["name"], "ask_user");
        assert_eq!(tool["strict"], false);
        assert_eq!(
            tool["parameters"]["properties"]["questions"]["items"]["required"],
            json!(["prompt"])
        );
        assert_eq!(plan["store"], false);
        assert_eq!(plan["stream"], true);
        assert!(plan.get("previous_response_id").is_none());
    }

    #[test]
    fn cache_key_is_sent_when_present() {
        let request = CompletionRequest {
            instructions: "x".into(),
            model: "openai/gpt-fixture".into(),
            history: vec![Message::User("hi".into())],
            effort: None,
            cache_key: Some("ses_fixture".into()),
            tools: Vec::new(),
        };
        let body = request_body(&request, false).unwrap();
        assert_eq!(body["prompt_cache_key"], "ses_fixture");
        let request = CompletionRequest {
            cache_key: None,
            ..request
        };
        let body = request_body(&request, false).unwrap();
        assert!(body.get("prompt_cache_key").is_none());
    }

    #[test]
    fn effort_is_nested_for_key_and_plan_and_default_is_omitted() {
        let request = CompletionRequest {
            instructions: "x".into(),
            model: "openai/gpt-fixture".into(),
            history: vec![Message::User("hi".into())],
            effort: Some(paper_core::route::Effort::High),
            cache_key: None,
            tools: Vec::new(),
        };
        for plan in [false, true] {
            let body = request_body(&request, plan).unwrap();
            assert_eq!(body["reasoning"]["effort"], "high");
        }
        let request = CompletionRequest {
            effort: Some(paper_core::route::Effort::Default),
            ..request
        };
        assert!(request_body(&request, false)
            .unwrap()
            .get("reasoning")
            .is_none());
    }

    #[test]
    fn codex_rate_limit_headers_prefer_the_weekly_window() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-codex-primary-used-percent",
            HeaderValue::from_static("42.5"),
        );
        headers.insert(
            "x-codex-primary-window-minutes",
            HeaderValue::from_static("300"),
        );
        headers.insert(
            "x-codex-primary-reset-after-seconds",
            HeaderValue::from_static("60"),
        );
        headers.insert(
            "x-codex-secondary-used-percent",
            HeaderValue::from_static("17"),
        );
        headers.insert(
            "x-codex-secondary-window-minutes",
            HeaderValue::from_static("10080"),
        );
        headers.insert(
            "x-codex-secondary-reset-at",
            HeaderValue::from_static("1800000000"),
        );
        let snapshot = rate_limit_snapshot(&headers).expect("snapshot");
        assert_eq!(snapshot.used_percent, 17.0);
        assert_eq!(snapshot.short_window.as_ref().unwrap().used_percent, 42.5);
        assert_eq!(snapshot.window_minutes, 10080);
        assert_eq!(snapshot.resets_at, Some(1_800_000_000));
        assert!(rate_limit_snapshot(&HeaderMap::new()).is_none());
    }
}
