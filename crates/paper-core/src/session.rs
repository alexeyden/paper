use crate::{event::Status, ids::SessionId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: SessionId,
    pub name: String,
    pub cwd: String,
    pub model: String,
    #[serde(default)]
    pub route: crate::route::Route,
    #[serde(default)]
    pub effort: crate::route::Effort,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<Box<crate::preset::Preset>>,
    pub provider: String,
    pub status: Status,
    pub archived: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<crate::peer::ChildPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_tool: Option<String>,
    pub provenance: Option<Provenance>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Provenance {
    pub source_id: SessionId,
    pub through_seq: u64,
}

impl SessionMeta {
    pub fn selection(&self) -> crate::route::Selection {
        crate::route::Selection {
            route: self.route.clone(),
            model: self.model.clone(),
        }
    }
}
