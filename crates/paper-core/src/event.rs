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
    Waiting,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Cancelled,
    StepLimit,
    GoalStopped,
    BudgetExhausted,
    ProviderFailure,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Terminal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureKind>,
    pub outcome: Outcome,
    pub interrupted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Terminal {
    pub fn cancelled() -> Self {
        Self {
            outcome: Outcome::Cancelled,
            failure: None,
            interrupted: true,
            message: Some("Turn interrupted".into()),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Authentication,
    Quota,
    PlanLimit,
    Transport,
    InvalidRequest,
    IdleTimeout,
    Cancelled,
    Incomplete,
    Refusal,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OpenAiReplay {
    pub version: u32,
    pub model: String,
    #[serde(default)]
    pub plan: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub items: Vec<Value>,
}

impl std::fmt::Debug for OpenAiReplay {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenAiReplay")
            .field("version", &self.version)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl Record {
    pub fn hide_provider_state(&mut self) {
        if let Event::OpenAiReplay { replay } = &mut self.event {
            *replay = None;
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    #[serde(
        default,
        alias = "prompt_cache_hit_tokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<crate::route::Selection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_estimate: Option<CostEstimate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostEstimate {
    pub usd: f64,
    pub rates_as_of: chrono::NaiveDate,
}

impl Usage {
    /// Child budgets count fresh input plus output. Missing cache data
    /// means all reported input is charged.
    pub fn child_budget_tokens(&self) -> u64 {
        self.prompt_tokens
            .saturating_sub(self.cached_input_tokens.unwrap_or(0))
            .saturating_add(self.completion_tokens)
    }

    pub fn add(&mut self, request: &Usage) {
        let first =
            self.total_tokens == 0 && self.prompt_tokens == 0 && self.completion_tokens == 0;
        if first {
            self.selection.clone_from(&request.selection);
            self.cost_estimate.clone_from(&request.cost_estimate);
        } else {
            if self.selection != request.selection {
                self.selection = None;
            }
            self.cost_estimate = self
                .cost_estimate
                .take()
                .zip(request.cost_estimate.as_ref())
                .filter(|(old, new)| old.rates_as_of == new.rates_as_of)
                .map(|(mut old, new)| {
                    old.usd += new.usd;
                    old
                });
        }
        self.prompt_tokens = self.prompt_tokens.saturating_add(request.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(request.completion_tokens);
        if let Some(cached) = request.cached_input_tokens {
            self.cached_input_tokens =
                Some(self.cached_input_tokens.unwrap_or(0).saturating_add(cached));
        }
        self.total_tokens = self.total_tokens.saturating_add(request.total_tokens);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum Event {
    #[serde(rename = "session.created")]
    SessionCreated {
        cwd: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route: Option<crate::route::Route>,
    },
    #[serde(rename = "session.metadata")]
    SessionMetadata { name: String, provider: String },
    #[serde(rename = "session.selection")]
    SessionSelection(crate::route::Selection),
    #[serde(rename = "session.preset")]
    SessionPreset(Option<Box<crate::preset::Preset>>),
    #[serde(rename = "session.effort")]
    SessionEffort(crate::route::Effort),
    #[serde(rename = "session.archive")]
    SessionArchive { archived: bool },
    #[serde(rename = "session.forked")]
    SessionForked(Provenance),
    #[serde(rename = "prompt.accepted")]
    PromptAccepted { submission_id: String, text: String },
    #[serde(rename = "input.accepted")]
    InputAccepted {
        submission_id: String,
        text: String,
        source: crate::schedule::InputSource,
    },
    #[serde(rename = "agent.received")]
    PeerReceived(crate::peer::PeerMessage),
    #[serde(rename = "agent.incorporated")]
    PeerIncorporated { submission_id: String, text: String },
    #[serde(rename = "agent.warning")]
    ClaimWarning { owner: SessionId, path: String },
    #[serde(rename = "agent.policy")]
    ChildPolicy(crate::peer::ChildPolicy),
    #[serde(rename = "question.waiting")]
    QuestionWaiting(crate::question::WaitingQuestion),
    #[serde(rename = "question.resolved")]
    QuestionResolved {
        id: crate::ids::QuestionId,
        resolution: crate::question::Resolution,
    },
    #[serde(rename = "question.continued")]
    QuestionContinued {},
    #[serde(rename = "todo.changed")]
    TodoChanged {
        version: u32,
        items: Vec<crate::work::TodoItem>,
    },
    #[serde(rename = "goal.changed")]
    GoalChanged(crate::work::Goal),
    #[serde(rename = "goal.request_started")]
    GoalRequestStarted {
        goal_id: crate::ids::GoalId,
        estimate: u64,
    },
    #[serde(rename = "goal.request_charged")]
    GoalRequestCharged {
        request_seq: u64,
        goal_id: crate::ids::GoalId,
        tokens: u64,
        estimated: bool,
    },
    #[serde(rename = "schedule.changed")]
    ScheduleChanged {
        id: crate::ids::ScheduleId,
        schedule: Option<crate::schedule::Schedule>,
    },
    #[serde(rename = "schedule.count")]
    ScheduleCount { count: usize },
    #[serde(rename = "monitor.changed")]
    MonitorChanged(crate::monitor::Monitor),
    #[serde(rename = "monitor.progress")]
    MonitorProgress {
        id: crate::ids::MonitorId,
        progress: crate::monitor::Progress,
    },
    #[serde(rename = "monitor.tail")]
    MonitorTail {
        id: crate::ids::MonitorId,
        lines: Vec<crate::monitor::MonitorLine>,
    },
    #[serde(rename = "monitor.finished")]
    MonitorFinished {
        id: crate::ids::MonitorId,
        outcome: crate::monitor::Completion,
    },
    #[serde(rename = "monitor.output")]
    MonitorOutput {
        id: crate::ids::MonitorId,
        lines: Vec<crate::monitor::MonitorLine>,
    },
    #[serde(rename = "provider.openai.replay")]
    OpenAiReplay {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<OpenAiReplay>,
    },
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
    #[serde(rename = "image.artifact")]
    ImageArtifact {
        first_text_seq: u64,
        source: String,
        path: String,
    },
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
    #[serde(rename = "rate.limit")]
    RateLimit { snapshot: RateLimitSnapshot },
    #[serde(rename = "turn.completed")]
    TurnCompleted(Terminal),
    #[serde(rename = "turn.failed")]
    TurnFailed(Terminal),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateLimitSnapshot {
    pub used_percent: f64,
    pub window_minutes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_window: Option<QuotaWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub label: String,
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundTool {
    pub start_seq: u64,
    pub call: ToolCall,
}
