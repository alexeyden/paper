#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlockId {
    pub session: String,
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Muted,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    User(String),
    Plain {
        label: Option<String>,
        text: String,
        tone: Tone,
    },
    Markdown(String),
    Disclosure {
        title: String,
        text: String,
        tone: Tone,
        open: bool,
    },
    ToolGroup(ToolGroup),
}

impl Content {
    pub(crate) fn default_open(&self) -> bool {
        match self {
            Self::Disclosure { open, .. } => *open,
            Self::ToolGroup(_) => false,
            _ => true,
        }
    }

    pub fn first_code(&self) -> Option<String> {
        match self {
            Self::Markdown(source) => crate::markdown::first_code(source),
            _ => None,
        }
    }

    pub fn text(&self) -> Cow<'_, str> {
        match self {
            Self::User(text)
            | Self::Plain { text, .. }
            | Self::Markdown(text)
            | Self::Disclosure { text, .. } => Cow::Borrowed(text),
            Self::ToolGroup(group) => Cow::Owned(
                group
                    .calls
                    .iter()
                    .enumerate()
                    .map(|(index, call)| format!("{}\n{}", call.heading(index), call.details()))
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Completed,
    Failed,
    Unknown,
}

impl ToolStatus {
    pub fn tone(self) -> Tone {
        match self {
            Self::Running | Self::Unknown => Tone::Muted,
            Self::Completed => Tone::Normal,
            Self::Failed => Tone::Error,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Unknown => "Outcome unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolEntry {
    pub name: String,
    pub preview: Option<String>,
    pub arguments: Option<String>,
    pub output: Option<String>,
    pub status: ToolStatus,
}

impl ToolEntry {
    pub fn heading(&self, index: usize) -> String {
        format!("{}. {} · {}", index + 1, self.name, self.status.label())
    }

    fn description(&self) -> String {
        self.preview.as_ref().map_or_else(
            || self.name.clone(),
            |preview| format!("{} {preview}", self.name),
        )
    }

    pub fn details(&self) -> String {
        let arguments = self.arguments.as_deref().unwrap_or("Unavailable");
        let output = self.output.as_deref().unwrap_or("—");
        format!("Arguments\n{arguments}\n\nOutput\n{output}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGroup {
    pub calls: Vec<ToolEntry>,
}

impl ToolGroup {
    pub fn summary(&self) -> (String, Tone) {
        let count = self.calls.len();
        if let [call] = self.calls.as_slice() {
            return (
                format!("{} · {}", call.status.label(), call.description()),
                call.status.tone(),
            );
        }
        let failed = self
            .calls
            .iter()
            .filter(|call| call.status == ToolStatus::Failed)
            .count();
        let completed = self
            .calls
            .iter()
            .filter(|call| call.status == ToolStatus::Completed)
            .count();
        if let Some(call) = self
            .calls
            .iter()
            .find(|call| call.status == ToolStatus::Running)
        {
            return (
                format!(
                    "{count} tool calls · {}/{count} finished · Running: {}",
                    failed + completed,
                    call.description()
                ),
                Tone::Muted,
            );
        }
        let mut summary = format!("{count} tool calls · {completed} completed");
        if failed > 0 {
            summary.push_str(&format!(" · {failed} failed"));
        }
        let unknown = count - failed - completed;
        if unknown > 0 {
            summary.push_str(&format!(" · {unknown} outcome unknown"));
        }
        (
            summary,
            if failed > 0 {
                Tone::Error
            } else if unknown > 0 {
                Tone::Muted
            } else {
                Tone::Normal
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: BlockId,
    pub revision: u64,
    pub content: Content,
    pub image_artifacts: Vec<(String, String)>,
}
use std::borrow::Cow;
