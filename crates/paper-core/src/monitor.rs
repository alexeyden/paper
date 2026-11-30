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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Monitor {
    pub version: u32,
    pub id: MonitorId,
    pub name: String,
    pub status: MonitorStatus,
    pub exit_code: Option<i32>,
    pub detail: Option<String>,
    pub dropped_bytes: u64,
    pub dropped_lines: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorLine {
    pub stream: String,
    pub text: String,
    pub truncated: bool,
}
