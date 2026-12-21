use crate::ids::{ClaimId, MessageId, SessionId, TurnId, WaitId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerMessage {
    pub id: MessageId,
    pub from: SessionId,
    pub to: SessionId,
    pub summary: String,
    pub body: String,
    #[serde(rename = "replyTo")]
    pub reply_to: Option<MessageId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<Completion>,
    pub origin: String,
    pub at: DateTime<Utc>,
}

impl PeerMessage {
    pub fn excerpt(&self, limit: usize) -> String {
        let text = format!(
            "Message {} from {} ({}){}\n{}\n{}",
            self.id.0,
            self.from.0,
            self.origin,
            self.reply_to
                .as_ref()
                .map_or_else(String::new, |id| format!(" in reply to {}", id.0)),
            self.summary,
            self.body
        );
        text[..text.floor_char_boundary(limit.min(text.len()))].to_owned()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildPolicy {
    pub parent: Option<SessionId>,
    pub tools: Vec<String>,
    pub siblings: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spawn {
    // Older receipts and standalone RPC spawns have no parent turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<Box<crate::preset::Preset>>,
    pub child: SessionId,
    pub cwd: String,
    pub model: String,
    #[serde(default)]
    pub route: crate::route::Route,
    pub prompt: String,
    pub policy: ChildPolicy,
    pub goal: Option<crate::ids::GoalId>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinishedTask {
    pub turn: crate::ids::TurnId,
    pub submission: Option<String>,
    pub outcome: crate::event::Outcome,
    pub text: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Completion {
    pub turn_id: Option<TurnId>,
    pub outcome: Option<crate::event::Outcome>,
    pub finished_at: DateTime<Utc>,
    pub waits: Vec<WaitId>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Claim {
    pub id: ClaimId,
    pub owner: SessionId,
    pub path: String,
    pub kind: String,
    pub mode: String,
    pub activity: DateTime<Utc>,
    pub expiry: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerSummary {
    pub id: SessionId,
    pub name: String,
    pub cwd: String,
    pub repo: Option<String>,
    pub repo_name: Option<String>,
    pub parent: Option<SessionId>,
    pub status: crate::event::Status,
    pub current_tool: Option<String>,
    pub last_activity: DateTime<Utc>,
    pub claims: Vec<Claim>,
}
