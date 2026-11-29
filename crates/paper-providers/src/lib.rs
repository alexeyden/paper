mod deepseek;
mod schema;

pub use deepseek::DeepSeek;

use futures_util::Stream;
use paper_core::{
    event::Usage,
    tool::{ToolCall, ToolDefinition, ToolResult},
};
use std::pin::Pin;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, serde::Serialize)]
pub enum Message {
    User(String),
    Assistant {
        text: String,
        reasoning: String,
        calls: Vec<ToolCall>,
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
    Done(StopReason),
}

pub type EventStream = Pin<Box<dyn Stream<Item = anyhow::Result<ProviderEvent>> + Send>>;

#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> anyhow::Result<EventStream>;
}
