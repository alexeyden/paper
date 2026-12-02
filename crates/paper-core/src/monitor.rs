use crate::ids::MonitorId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorStatus {
    Running,
    Exited,
    Failed,
    Interrupted,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionMode {
    Exit,
    Signal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    pub ok: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Progress {
    pub bytes: u64,
    pub total: Option<u64>,
}

impl Progress {
    pub fn valid(self) -> bool {
        self.total
            .is_none_or(|total| total > 0 && self.bytes <= total)
    }

    pub fn percent(self) -> Option<u8> {
        self.total
            .filter(|&total| total > 0)
            .map(|total| ((u128::from(self.bytes.min(total)) * 100) / u128::from(total)) as u8)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Monitor {
    pub version: u32,
    pub id: MonitorId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<CompletionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Completion>,
    pub status: MonitorStatus,
    pub exit_code: Option<i32>,
    pub detail: Option<String>,
    pub dropped_bytes: u64,
    pub dropped_lines: u64,
}

impl Monitor {
    pub fn task_status(&self) -> MonitorStatus {
        self.outcome.as_ref().map_or(self.status, |outcome| {
            if outcome.ok {
                MonitorStatus::Exited
            } else {
                MonitorStatus::Failed
            }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorLine {
    pub stream: String,
    pub text: String,
    pub truncated: bool,
}
