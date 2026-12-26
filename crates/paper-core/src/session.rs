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

/// Shared by the interactive client and the turn worker. The Markdown itself
/// lives in the workspace, never in the session settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Draft {
    pub path: std::path::PathBuf,
    pub visible: bool,
    pub percent: u16,
}

impl Draft {
    pub fn load(dir: &std::path::Path) -> std::io::Result<Option<Self>> {
        match std::fs::read(dir.join("draft.json")) {
            Ok(data) => {
                let draft: Self = serde_json::from_slice(&data)?;
                if !draft.path.is_absolute() || !(25..=75).contains(&draft.percent) {
                    return Err(std::io::Error::other("invalid draft settings"));
                }
                Ok(Some(draft))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, dir: &std::path::Path) -> std::io::Result<()> {
        let file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&file, self)?;
        file.persist(dir.join("draft.json"))?;
        Ok(())
    }
}
