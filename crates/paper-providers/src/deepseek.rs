use crate::{
    http, schema,
    sse::{Sse, MAX_EVENT_BYTES},
    CompletionRequest, EventStream, Message, Provider, ProviderEvent, StopReason,
};
use anyhow::{bail, ensure, Context, Result};
use paper_core::{config::DeepSeekConfig, event::Usage, ids::ToolCallId, tool::ToolCall};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use tokio_util::sync::CancellationToken;

const MAX_CALLS: usize = 128;

pub struct DeepSeek {
    client: Client,
    endpoint: Url,
    key: Option<String>,
    idle_timeout: Duration,
}

impl DeepSeek {
    pub fn new(config: &DeepSeekConfig, key: Option<String>) -> Result<Self> {
        let mut endpoint = Url::parse(&config.base_url)
            .map_err(|_| anyhow::anyhow!("invalid DeepSeek base URL"))?;
        ensure!(
            matches!(endpoint.scheme(), "http" | "https")
                && endpoint.host().is_some()
                && endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.query().is_none()
                && endpoint.fragment().is_none(),
            "invalid DeepSeek base URL"
        );
        endpoint
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid DeepSeek base URL"))?
            .pop_if_empty()
            .extend(["chat", "completions"]);
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| anyhow::anyhow!("could not initialize DeepSeek HTTP client"))?;
        Ok(Self {
            client,
            endpoint,
            key,
            idle_timeout: Duration::from_secs(config.idle_timeout_secs),
        })
    }

    async fn connect(&self, body: &Value, cancel: &CancellationToken) -> Result<reqwest::Response> {
        let key = self
            .key
            .as_deref()
            .filter(|key| !key.is_empty())
            .context("DeepSeek API key is missing from the daemon environment")?;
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
}

#[async_trait::async_trait]
impl Provider for DeepSeek {
    async fn models(&self) -> Result<Vec<String>> {
        http::models(
            &self.client,
            &self.endpoint,
            self.key.as_deref().context("Missing DeepSeek API key")?,
            2,
            self.idle_timeout,
            false,
        )
        .await
    }

    async fn stream(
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
            "duplicate tool name after DeepSeek schema conversion"
        );
        let mut messages = vec![json!({"role":"system","content":request.instructions})];
        messages.extend(request.history.iter().map(wire_message));
        let model = request
            .model
            .strip_prefix("deepseek/")
            .unwrap_or(&request.model);
        let body = json!({
            "model":model, "messages":messages, "tools":tools, "stream":true,
            "stream_options":{"include_usage":true}
        });
        let mut response = self.connect(&body, &cancel).await?;
        let idle_timeout = self.idle_timeout;
        Ok(Box::pin(async_stream::try_stream! {
            let mut sse = Sse::default();
            let mut calls = Calls::default();
            let mut finish = None;
            loop {
                let chunk = http::chunk(&mut response, idle_timeout, &cancel, "DeepSeek stream ended before its final marker").await?;
                for byte in chunk {
                    let Some(data) = sse.push(byte)? else { continue };
                    if data == b"[DONE]" {
                        let stop = finish.context("DeepSeek stream missing finish reason")?;
                        let complete = calls.finish(&names)?;
                        if matches!(stop, StopReason::ToolCalls | StopReason::Stop)
                            && (stop == StopReason::ToolCalls) == complete.is_empty()
                        {
                            Err(anyhow::anyhow!("DeepSeek finish reason did not match tool calls"))?;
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
                        .map_err(|_| anyhow::anyhow!("invalid DeepSeek stream frame"))?;
                    if frame.error.is_some() {
                        Err(anyhow::anyhow!("DeepSeek reported a stream error"))?;
                    }
                    for choice in frame.choices {
                        // Chat Completions returns one choice for this request.
                        if choice.index != 0 || finish.is_some() {
                            Err(anyhow::anyhow!("unexpected DeepSeek stream choice"))?;
                        }
                        if let Some(delta) = choice.delta {
                            if let Some(text) = delta.reasoning_content.filter(|s| !s.is_empty()) {
                                yield ProviderEvent::ReasoningDelta(text);
                            }
                            if let Some(text) = delta.content.filter(|s| !s.is_empty()) {
                                yield ProviderEvent::TextDelta(text);
                            }
                            for fragment in delta.tool_calls {
                                calls.push(choice.index, fragment)?;
                            }
                        }
                        if let Some(reason) = choice.finish_reason {
                            finish = Some(stop_reason(&reason)?);
                        }
                    }
                    if let Some(usage) = frame.usage {
                        yield ProviderEvent::Usage(usage);
                    }
                }
            }
        }))
    }
}

fn wire_message(message: &Message) -> Value {
    match message {
        Message::User(text) => json!({"role":"user","content":text}),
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

fn stop_reason(reason: &str) -> Result<StopReason> {
    Ok(match reason {
        "stop" => StopReason::Stop,
        "tool_calls" => StopReason::ToolCalls,
        "length" => StopReason::Length,
        "content_filter" => StopReason::ContentFilter,
        "insufficient_system_resource" => StopReason::ResourceLimit,
        "aborted" => StopReason::Aborted,
        _ => bail!("unknown DeepSeek finish reason"),
    })
}

#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<Usage>,
    error: Option<Value>,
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
    fn push(&mut self, choice: usize, fragment: Fragment) -> Result<()> {
        let position = self
            .indices
            .entry((choice, fragment.index))
            .or_insert(self.ordered.len());
        if *position == self.ordered.len() {
            ensure!(*position < MAX_CALLS, "too many DeepSeek tool calls");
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
            "DeepSeek tool call exceeds size limit"
        );
        Ok(())
    }

    fn finish(self, names: &HashMap<String, &str>) -> Result<Vec<ToolCall>> {
        let mut seen = HashSet::new();
        self.ordered
            .into_iter()
            .map(|call| {
                ensure!(
                    !call.id.is_empty() && !call.name.is_empty() && seen.insert(call.id.clone()),
                    "DeepSeek tool call has missing or duplicate identity"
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
