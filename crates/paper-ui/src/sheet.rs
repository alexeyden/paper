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
    Question(QuestionWidget),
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
    Activity {
        icon: &'static str,
        title: String,
        text: String,
    },
    ToolGroup(ToolGroup),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestionWidget {
    pub title: String,
    pub prompt: String,
    pub input: QuestionInput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionInput {
    Choices {
        items: Vec<String>,
        selected: usize,
        checked: Option<Vec<bool>>,
    },
    Text {
        rows: Vec<String>,
        caret: [usize; 2],
    },
}

#[derive(Default)]
pub struct ResponseOutline {
    pub title: String,
    pub title_heading: Option<usize>,
    pub headings: Vec<(u8, String)>,
}

impl Content {
    pub(crate) fn default_open(&self) -> bool {
        match self {
            Self::Disclosure { open, .. } => *open,
            Self::Activity { .. } | Self::ToolGroup(_) => false,
            _ => true,
        }
    }

    pub fn response_outline(&self) -> Option<ResponseOutline> {
        match self {
            Self::Markdown(source) => Some(crate::markdown::outline(source)),
            _ => None,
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
            | Self::Activity { text, .. }
            | Self::Disclosure { text, .. } => Cow::Borrowed(text),
            Self::Question(widget) => Cow::Borrowed(&widget.prompt),
            Self::ToolGroup(group) => {
                let reasoning = group
                    .reasoning
                    .as_ref()
                    .map(|reasoning| format!("{}\n{}", reasoning.title(), reasoning.text));
                Cow::Owned(
                    reasoning
                        .into_iter()
                        .chain(group.calls.iter().enumerate().map(|(index, call)| {
                            format!("{}\n{}", call.heading(index), call.details())
                        }))
                        .collect::<Vec<_>>()
                        .join("\n\n"),
                )
            }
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
    pub path: Option<String>,
    pub arguments: Option<String>,
    pub output: Option<String>,
    pub status: ToolStatus,
}

fn display_name(name: &str) -> &str {
    match name {
        "fs.read" => "Read",
        "notes.read" => "Read notes",
        "notes.edit" => "Update notes",
        "vplot" => "Validate plot",
        "fs.write" => "Write",
        "fs.edit" => "Edit",
        "fs.list" => "List",
        "fs.glob" => "Glob",
        "fs.grep" => "Search",
        "shell.run" => "Shell",
        "web.search" => "Web search",
        "web.fetch" => "Fetch",
        "ask.user" => "Question",
        "agent.spawn" => "Spawn agent",
        "agent.send" => "Send message",
        "agent.wait" => "Wait for agent",
        "memory.save" => "Save memory",
        "memory.read" => "Read memory",
        _ => name,
    }
}

impl ToolEntry {
    pub fn label(&self) -> &str {
        display_name(&self.name)
    }

    pub fn heading(&self, index: usize) -> String {
        format!(
            "{}. {} · {}",
            index + 1,
            display_name(&self.name),
            self.status.label()
        )
    }

    pub(crate) fn description(&self) -> String {
        self.preview.as_ref().map_or_else(
            || self.name.clone(),
            |preview| format!("{} {preview}", self.name),
        )
    }

    pub fn details(&self) -> String {
        let arguments = self.arguments.as_deref().unwrap_or("Unavailable");
        let output = self.output.as_deref().unwrap_or("—");
        format!("Input\n{arguments}\n\nResult\n{output}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolReasoning {
    pub text: String,
    pub seconds: Option<i64>,
}

impl ToolReasoning {
    pub fn title(&self) -> String {
        match self.seconds.filter(|seconds| *seconds > 0) {
            Some(seconds) => format!("Thought for {seconds}s"),
            None => "Thought".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGroup {
    pub calls: Vec<ToolEntry>,
    pub reasoning: Option<ToolReasoning>,
}

impl ToolGroup {
    pub fn finished_summary(&self) -> Option<(String, Tone)> {
        let mut clauses = Vec::new();
        let mut actions = Vec::new();
        let mut paths = std::collections::HashSet::new();
        let mut failed = 0;
        let mut unknown = 0;
        for call in &self.calls {
            match call.status {
                ToolStatus::Running => continue,
                ToolStatus::Failed => {
                    failed += 1;
                    continue;
                }
                ToolStatus::Unknown => {
                    unknown += 1;
                    continue;
                }
                ToolStatus::Completed => {}
            }
            let (verb, noun) = match call.name.as_str() {
                "fs.read" | "fs.write" | "fs.edit" if call.path.is_some() => {
                    if !paths.insert((&call.name, &call.path)) {
                        continue;
                    }
                    let verb = match call.name.as_str() {
                        "fs.read" => "read",
                        "fs.write" => "wrote",
                        _ => "edited",
                    };
                    (verb, "file")
                }
                "shell.run" => ("ran", "shell command"),
                "fs.grep" | "fs.glob" | "web.search" => ("ran", "search"),
                "fs.list" => ("listed", "directory"),
                "web.fetch" => ("fetched", "page"),
                "agent.spawn" => ("started", "agent"),
                "agent.send" => ("sent", "message"),
                _ => ("made", "tool call"),
            };
            if let Some((_, _, n)) = actions
                .iter_mut()
                .find(|(v, o, _)| (*v, *o) == (verb, noun))
            {
                *n += 1;
            } else {
                actions.push((verb, noun, 1));
            }
        }
        if actions.is_empty() && failed == 0 && unknown == 0 && self.reasoning.is_none() {
            return None;
        }
        if let Some(reasoning) = &self.reasoning {
            clauses.push(reasoning.title().to_lowercase());
        }
        for (verb, noun, count) in actions {
            let plural = match (count, noun) {
                (1, _) => noun.to_owned(),
                (_, "search") => "searches".into(),
                (_, "directory") => "directories".into(),
                _ => format!("{noun}s"),
            };
            clauses.push(format!("{verb} {count} {plural}"));
        }
        if failed > 0 {
            let noun = if failed == 1 { "call" } else { "calls" };
            clauses.push(format!("{failed} {noun} failed"));
        }
        if unknown > 0 {
            let noun = if unknown == 1 { "outcome" } else { "outcomes" };
            clauses.push(format!("{unknown} unknown {noun}"));
        }
        let mut summary = clauses.join(", ");
        summary[..1].make_ascii_uppercase();
        let tone = if failed > 0 {
            Tone::Error
        } else if unknown > 0 {
            Tone::Muted
        } else {
            Tone::Normal
        };
        Some((summary, tone))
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
