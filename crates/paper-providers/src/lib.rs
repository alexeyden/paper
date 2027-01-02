mod chat;
mod deepseek;
mod http;
mod kimi;
mod local;
mod openai;
mod sse;

pub use openai::OpenAi;
mod schema;

pub use deepseek::DeepSeek;
pub use kimi::Kimi;
pub use local::Local;

/// The tool name exposed in chat-completions requests.
pub fn deepseek_tool_name(name: &str) -> String {
    schema::wire_name(name)
}

use futures_util::Stream;
use paper_core::{
    event::Usage,
    route::Effort,
    tool::{ToolCall, ToolDefinition, ToolResult},
};
use std::pin::Pin;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, serde::Serialize)]
pub enum Message {
    User(String),
    UserImages {
        text: String,
        #[serde(skip)]
        images: Vec<paper_core::tool::ImageInput>,
    },
    Assistant {
        text: String,
        reasoning: String,
        calls: Vec<ToolCall>,
        #[serde(skip)]
        replay: Option<paper_core::event::OpenAiReplay>,
    },
    Tool {
        call: ToolCall,
        result: ToolResult,
    },
}

pub struct CompletionRequest {
    pub instructions: String,
    pub history: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub model: String,
    /// Reasoning depth. None preserves the selected model's default.
    pub effort: Option<Effort>,
    /// Stable key for provider prompt caching. Plan endpoints key their cache
    /// by conversation; a session-stable value raises the cache hit rate.
    pub cache_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    ResourceLimit,
    Aborted,
}

#[derive(Debug)]
pub enum ProviderEvent {
    TextDelta(String),
    ReasoningDelta(String),
    ToolCall(ToolCall),
    Usage(Usage),
    RateLimit(paper_core::event::RateLimitSnapshot),
    Replay(paper_core::event::OpenAiReplay),
    Done(StopReason),
}

pub type EventStream = Pin<Box<dyn Stream<Item = anyhow::Result<ProviderEvent>> + Send>>;

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct AccountBalance {
    pub currency: String,
    pub total_balance: String,
}

#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    async fn models(&self) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// Current provider-reported usage windows, when the provider exposes them.
    async fn quota(&self) -> anyhow::Result<Vec<paper_core::event::QuotaWindow>> {
        Ok(Vec::new())
    }

    async fn balance(&self) -> anyhow::Result<Vec<AccountBalance>> {
        Ok(Vec::new())
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> anyhow::Result<EventStream>;
}

pub use paper_core::event::FailureKind;

#[derive(Debug)]
pub struct Failure {
    pub kind: FailureKind,
    message: String,
    before_inference: bool,
}

impl Failure {
    pub fn rejected_before_inference(&self) -> bool {
        self.before_inference
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

fn failure(kind: FailureKind, message: impl Into<String>) -> anyhow::Error {
    Failure {
        kind,
        message: message.into(),
        before_inference: false,
    }
    .into()
}

fn rejection(kind: FailureKind, message: impl Into<String>) -> anyhow::Error {
    Failure {
        kind,
        message: message.into(),
        before_inference: true,
    }
    .into()
}

/// A single credential renewal after an authentication rejection.
pub type RefreshCredential = Box<
    dyn FnOnce(String) -> Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send>>
        + Send,
>;
