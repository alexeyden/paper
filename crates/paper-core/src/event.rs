use crate::{
    ids::{SessionId, ToolCallId, TurnId},
    session::Provenance,
    tool::{ToolCall, ToolResult},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub v: u32,
    pub session_id: SessionId,
    pub seq: u64,
    pub at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    #[serde(flatten)]
    pub event: Event,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Idle,
    Busy,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Cancelled,
    StepLimit,
    ProviderFailure,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Terminal {
    pub outcome: Outcome,
    pub interrupted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Terminal {
    pub fn cancelled() -> Self {
        Self {
            outcome: Outcome::Cancelled,
            interrupted: true,
            message: Some("Turn interrupted".into()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum Event {
    #[serde(rename = "session.created")]
    SessionCreated { cwd: String, model: String },
    #[serde(rename = "session.metadata")]
    SessionMetadata { name: String, provider: String },
    #[serde(rename = "session.archive")]
    SessionArchive { archived: bool },
    #[serde(rename = "session.forked")]
    SessionForked(Provenance),
    #[serde(rename = "prompt.accepted")]
    PromptAccepted { submission_id: String, text: String },
    #[serde(rename = "round.committed")]
    RoundCommitted { version: u32, tools: Vec<RoundTool> },
    #[serde(rename = "context.calibrated")]
    ContextCalibrated { tokens_per_byte: f64 },
    #[serde(rename = "context.compacted")]
    ContextCompacted {
        version: u32,
        model: String,
        through_seq: u64,
        summary: String,
    },
    #[serde(rename = "session.status")]
    SessionStatus { status: Status },
    #[serde(rename = "user.prompt")]
    UserPrompt { text: String },
    #[serde(rename = "turn.started")]
    TurnStarted {},
    #[serde(rename = "text.delta")]
    TextDelta { text: String },
    #[serde(rename = "reasoning.delta")]
    ReasoningDelta { text: String },
    #[serde(rename = "tool.started")]
    ToolStarted {
        call_id: ToolCallId,
        name: String,
        arguments: Value,
    },
    #[serde(rename = "tool.completed")]
    ToolCompleted {
        call_id: ToolCallId,
        name: String,
        result: ToolResult,
    },
    #[serde(rename = "usage")]
    Usage(Usage),
    #[serde(rename = "turn.completed")]
    TurnCompleted(Terminal),
    #[serde(rename = "turn.failed")]
    TurnFailed(Terminal),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundTool {
    pub start_seq: u64,
    pub call: ToolCall,
}
