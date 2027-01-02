use crate::{
    http, schema,
    sse::{Sse, MAX_EVENT_BYTES},
    CompletionRequest, EventStream, Message, ProviderEvent, StopReason,
};
use anyhow::{bail, ensure, Context, Result};
use paper_core::{
    event::Usage,
    ids::ToolCallId,
    route::{Effort, ProviderId},
    tool::ToolCall,
};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const MAX_CALLS: usize = 128;

pub(crate) struct ChatCompletions {
    client: Client,
    endpoint: Url,
    key: Option<String>,
    idle_timeout: Duration,
    provider: ProviderId,
    label: &'static str,
    stream_ended: &'static str,
}

impl ChatCompletions {
    pub(crate) fn new(
        provider: ProviderId,
        label: &'static str,
        stream_ended: &'static str,
        base_url: &str,
        idle_timeout_secs: u64,
        key: Option<String>,
    ) -> Result<Self> {
        let mut endpoint =
            Url::parse(base_url).map_err(|_| anyhow::anyhow!("invalid {label} base URL"))?;
        ensure!(
            matches!(endpoint.scheme(), "http" | "https")
                && endpoint.host().is_some()
                && endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.query().is_none()
                && endpoint.fragment().is_none(),
            "invalid {label} base URL"
        );
        endpoint
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid {label} base URL"))?
            .pop_if_empty()
            .extend(["chat", "completions"]);
        let mut builder = Client::builder();
        if provider == ProviderId::Local {
            ensure!(
                matches!(
                    endpoint.host_str(),
                    Some("127.0.0.1" | "[::1]" | "localhost")
                ),
                "Local provider requires a loopback URL"
            );
            builder = builder.no_proxy();
        }
        let client = builder
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| anyhow::anyhow!("could not initialize {label} HTTP client"))?;
        Ok(Self {
            client,
            endpoint,
            key,
            idle_timeout: Duration::from_secs(idle_timeout_secs),
            provider,
            label,
            stream_ended,
        })
    }

    async fn connect(&self, body: &Value, cancel: &CancellationToken) -> Result<reqwest::Response> {
        let key = self
            .key
            .as_deref()
            .filter(|key| !key.is_empty())
            .with_context(|| {
                format!(
                    "{} API key is missing from the daemon environment",
                    self.label
                )
            })?;
        http::connect(
            &self.client,
            &self.endpoint,
            key,
            body,
            self.idle_timeout,
            cancel,
            None,
        )
        .await
    }

    pub(crate) async fn balance(&self) -> Result<Vec<crate::AccountBalance>> {
        #[derive(Deserialize)]
        struct Response {
            balance_infos: Vec<crate::AccountBalance>,
        }

        let key = self
            .key
            .as_deref()
            .filter(|key| !key.is_empty())
            .context("Missing DeepSeek API key")?;
        let mut url = self.endpoint.clone();
        url.path_segments_mut()
            .expect("HTTP endpoint")
            .pop()
            .pop()
            .extend(["user", "balance"]);
        tokio::time::timeout(self.idle_timeout.min(Duration::from_secs(5)), async {
            let mut response = self
                .client
                .get(url)
                .bearer_auth(key)
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("DeepSeek balance request failed"))?;
            ensure!(
                response.status().is_success(),
                "DeepSeek balance returned HTTP {}",
                response.status()
            );
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("DeepSeek balance stream failed"))?
            {
                ensure!(
                    body.len() + chunk.len() <= 64 * 1024,
                    "DeepSeek balance response exceeds size limit"
                );
                body.extend_from_slice(&chunk);
            }
            Ok(serde_json::from_slice::<Response>(&body)?.balance_infos)
        })
        .await
        .context("DeepSeek balance request timed out")?
    }

    pub(crate) async fn models(&self) -> Result<Vec<String>> {
        http::models(
            &self.client,
            &self.endpoint,
            self.key
                .as_deref()
                .with_context(|| format!("Missing {} API key", self.label))?,
            2,
            self.idle_timeout,
            false,
        )
        .await
    }

    pub(crate) async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream> {
        let tools = schema::tools(&request.tools)?;
        let names: HashMap<_, _> = request
            .tools
            .iter()
            .map(|tool| (schema::wire_name(tool.name), tool.name))
            .collect();
        ensure!(
            names.len() == request.tools.len(),
            "duplicate tool name after {} schema conversion",
            self.label
        );
        let mut messages = vec![json!({"role":"system","content":request.instructions})];
        messages.extend(request.history.iter().map(wire_message));
        let prefix = format!("{}/", self.provider.name());
        let model = request
            .model
            .strip_prefix(&prefix)
            .unwrap_or(&request.model);
        let mut body = json!({
            "model":model, "messages":messages, "tools":tools, "stream":true,
            "stream_options":{"include_usage":true}
        });
        if let Some(effort) = request.effort.and_then(Effort::explicit) {
            body["reasoning_effort"] = json!(wire_effort(self.provider, effort));
        }
        let mut response = self.connect(&body, &cancel).await?;
        let idle_timeout = self.idle_timeout;
        let label = self.label;
        let stream_ended = self.stream_ended;
        Ok(Box::pin(async_stream::try_stream! {
            let mut sse = Sse::default();
            let mut calls = Calls::default();
            let mut finish = None;
            loop {
                let chunk = http::chunk(&mut response, idle_timeout, &cancel, stream_ended).await?;
                for byte in chunk {
                    let Some(data) = sse.push(byte)? else { continue };
                    if data == b"[DONE]" {
                        let stop = finish.with_context(|| format!("{label} stream missing finish reason"))?;
                        let complete = calls.finish(&names, label)?;
                        if matches!(stop, StopReason::ToolCalls | StopReason::Stop)
                            && (stop == StopReason::ToolCalls) == complete.is_empty()
                        {
                            Err(anyhow::anyhow!("{label} finish reason did not match tool calls"))?;
                        }
                        if stop == StopReason::ToolCalls {
                            for call in complete {
                                yield ProviderEvent::ToolCall(call);
                            }
                        }
                        yield ProviderEvent::Done(stop);
                        return;
                    }
                    let frame: Chunk = serde_json::from_slice(&data)
                        .map_err(|_| anyhow::anyhow!("invalid {label} stream frame"))?;
                    if frame.error.is_some() {
                        Err(anyhow::anyhow!("{label} reported a stream error"))?;
                    }
                    for choice in frame.choices {
                        // Chat Completions returns one choice for this request.
                        if choice.index != 0 || finish.is_some() {
                            Err(anyhow::anyhow!("unexpected {label} stream choice"))?;
                        }
                        if let Some(delta) = choice.delta {
                            if let Some(text) = delta.reasoning_content.filter(|s| !s.is_empty()) {
                                yield ProviderEvent::ReasoningDelta(text);
                            }
                            if let Some(text) = delta.content.filter(|s| !s.is_empty()) {
                                yield ProviderEvent::TextDelta(text);
                            }
                            for fragment in delta.tool_calls {
                                calls.push(choice.index, fragment, label)?;
                            }
                        }
                        if let Some(reason) = choice.finish_reason {
                            finish = Some(stop_reason(&reason, label)?);
                        }
                    }
                    if let Some(usage) = frame.usage {
                        yield ProviderEvent::Usage(usage.into());
                    }
                }
            }
        }))
    }
}

fn wire_message(message: &Message) -> Value {
    match message {
        Message::User(text) | Message::UserImages { text, .. } => {
            json!({"role":"user","content":text})
        }
        Message::Assistant {
            text,
            reasoning,
            calls,
            ..
        } => {
            let mut message =
                json!({"role":"assistant","content":text,"reasoning_content":reasoning});
            if !calls.is_empty() {
                message["tool_calls"] =
                    json!(calls.iter().map(|call| json!({
                    "type":"function","id":call.id,
                    "function":{"name":schema::wire_name(&call.name),"arguments":call.arguments}
                })).collect::<Vec<_>>());
            }
            message
        }
        Message::Tool { call, result } => json!({
            "role":"tool","tool_call_id":call.id, "content":serde_json::to_string(result).expect("serializable result")
        }),
    }
}

fn wire_effort(provider: ProviderId, effort: Effort) -> &'static str {
    match (provider, effort) {
        (ProviderId::Kimi, Effort::Medium) => "high",
        _ => effort.name(),
    }
}

fn stop_reason(reason: &str, label: &str) -> Result<StopReason> {
    Ok(match reason {
        "stop" => StopReason::Stop,
        "tool_calls" => StopReason::ToolCalls,
        "length" => StopReason::Length,
        "content_filter" => StopReason::ContentFilter,
        "insufficient_system_resource" => StopReason::ResourceLimit,
        "aborted" => StopReason::Aborted,
        _ => bail!("unknown {label} finish reason"),
    })
}

#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<WireUsage>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct WireUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    cached_input_tokens: Option<u64>,
    prompt_cache_hit_tokens: Option<u64>,
    prompt_tokens_details: Option<PromptTokensDetails>,
}

#[derive(Deserialize)]
struct PromptTokensDetails {
    cached_tokens: Option<u64>,
}

impl From<WireUsage> for Usage {
    fn from(usage: WireUsage) -> Self {
        let cached_input_tokens = usage
            .cached_input_tokens
            .or(usage.prompt_cache_hit_tokens)
            .or_else(|| {
                usage
                    .prompt_tokens_details
                    .and_then(|details| details.cached_tokens)
            });
        Self {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            cached_input_tokens,
            ..Self::default()
        }
    }
}

#[derive(Deserialize)]
struct Choice {
    index: usize,
    delta: Option<Delta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<Fragment>,
}

#[derive(Deserialize)]
struct Fragment {
    index: usize,
    id: Option<String>,
    function: Option<Function>,
}

#[derive(Deserialize)]
struct Function {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct Calls {
    indices: HashMap<(usize, usize), usize>,
    ordered: Vec<PartialCall>,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl Calls {
    fn push(&mut self, choice: usize, fragment: Fragment, label: &str) -> Result<()> {
        let position = self
            .indices
            .entry((choice, fragment.index))
            .or_insert(self.ordered.len());
        if *position == self.ordered.len() {
            ensure!(*position < MAX_CALLS, "too many {label} tool calls");
            self.ordered.push(PartialCall::default());
        }
        let call = &mut self.ordered[*position];
        call.id.push_str(&fragment.id.unwrap_or_default());
        if let Some(function) = fragment.function {
            call.name.push_str(&function.name.unwrap_or_default());
            call.arguments
                .push_str(&function.arguments.unwrap_or_default());
        }
        ensure!(
            call.id.len() <= 512
                && call.name.len() <= 128
                && call.arguments.len() <= MAX_EVENT_BYTES,
            "{label} tool call exceeds size limit"
        );
        Ok(())
    }

    fn finish(self, names: &HashMap<String, &str>, label: &str) -> Result<Vec<ToolCall>> {
        let mut seen = HashSet::new();
        self.ordered
            .into_iter()
            .map(|call| {
                ensure!(
                    !call.id.is_empty() && !call.name.is_empty() && seen.insert(call.id.clone()),
                    "{label} tool call has missing or duplicate identity"
                );
                let name = names
                    .get(&call.name)
                    .copied()
                    .unwrap_or(&call.name)
                    .to_owned();
                Ok(ToolCall {
                    id: ToolCallId(call.id),
                    name,
                    arguments: call.arguments,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_mapping_preserves_deepseek_and_maps_kimi_medium() {
        for effort in [Effort::Low, Effort::Medium, Effort::High, Effort::Max] {
            assert_eq!(wire_effort(ProviderId::Deepseek, effort), effort.name());
        }
        assert_eq!(wire_effort(ProviderId::Kimi, Effort::Low), "low");
        assert_eq!(wire_effort(ProviderId::Kimi, Effort::Medium), "high");
        assert_eq!(wire_effort(ProviderId::Kimi, Effort::High), "high");
        assert_eq!(wire_effort(ProviderId::Kimi, Effort::Max), "max");
    }
}
