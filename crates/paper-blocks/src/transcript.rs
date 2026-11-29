use paper_core::{
    event::{Event, Outcome, Record, Status, Usage},
    ids::{SessionId, ToolCallId, TurnId},
    rpc::Attached,
    tool::ToolResult,
};
use paper_ui::sheet::{Block, BlockId, Content, Tone};
use std::{
    collections::{HashMap, HashSet},
    fmt,
};

#[derive(Debug, PartialEq, Eq)]
pub struct SequenceError {
    pub expected: u64,
    pub received: u64,
}

impl fmt::Display for SequenceError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "Session event sequence gap (expected {}, got {})",
            self.expected, self.received
        )
    }
}

impl std::error::Error for SequenceError {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Passage {
    Text,
    Reasoning,
}

struct Tool {
    block: usize,
    arguments: String,
}

pub struct Transcript {
    pub session: SessionId,
    pub sequence: u64,
    pub cwd: String,
    pub model: String,
    pub status: Status,
    pub archived: bool,
    pub active: Option<TurnId>,
    pub usage: Option<Usage>,
    blocks: Vec<Block>,
    changed: Vec<usize>,
    prompts: HashSet<TurnId>,
    tools: HashMap<(Option<TurnId>, ToolCallId), Tool>,
    passage: Option<(Option<TurnId>, Passage, usize)>,
}

impl Transcript {
    pub fn new(session: SessionId) -> Self {
        Self {
            session,
            sequence: 0,
            cwd: String::new(),
            model: String::new(),
            status: Status::Idle,
            archived: false,
            active: None,
            usage: None,
            blocks: Vec::new(),
            changed: Vec::new(),
            prompts: HashSet::new(),
            tools: HashMap::new(),
            passage: None,
        }
    }

    pub fn from_attach(snapshot: Attached) -> Result<Self, SequenceError> {
        let mut view = Self::new(snapshot.session_id);
        for record in &snapshot.events {
            view.apply(record)?;
        }
        if view.sequence != snapshot.watermark {
            return Err(SequenceError {
                expected: snapshot.watermark,
                received: view.sequence,
            });
        }
        view.status = snapshot.status;
        Ok(view)
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    pub fn changes(&mut self) -> impl Iterator<Item = usize> + '_ {
        self.changed.drain(..)
    }

    pub fn apply(&mut self, record: &Record) -> Result<(), SequenceError> {
        if record.session_id != self.session || record.seq <= self.sequence {
            return Ok(());
        }
        let expected = self.sequence.saturating_add(1);
        if record.seq != expected {
            return Err(SequenceError {
                expected,
                received: record.seq,
            });
        }
        self.sequence = record.seq;
        let turn = &record.turn_id;
        match &record.event {
            Event::SessionCreated { cwd, model } => {
                self.cwd.clone_from(cwd);
                self.model.clone_from(model);
            }
            Event::SessionStatus { status } => self.status = *status,
            Event::UserPrompt { text } | Event::PromptAccepted { text, .. } => {
                if turn
                    .as_ref()
                    .is_none_or(|turn| self.prompts.insert(turn.clone()))
                {
                    self.passage = None;
                    self.push(Content::Plain {
                        label: Some("You".into()),
                        text: text.clone(),
                        tone: Tone::Normal,
                    });
                }
            }
            Event::TurnStarted {} => {
                self.active.clone_from(turn);
                self.passage = None;
            }
            Event::TextDelta { text } => self.delta(turn, Passage::Text, text),
            Event::ReasoningDelta { text } => self.delta(turn, Passage::Reasoning, text),
            Event::ToolStarted {
                call_id,
                name,
                arguments,
            } => {
                self.passage = None;
                let key = (turn.clone(), call_id.clone());
                if !self.tools.contains_key(&key) {
                    let arguments = serde_json::to_string_pretty(arguments).unwrap_or_default();
                    let block = self.push(tool_content(name, &arguments, None));
                    self.tools.insert(key, Tool { block, arguments });
                }
            }
            Event::ToolCompleted {
                call_id,
                name,
                result,
            } => {
                self.passage = None;
                let key = (turn.clone(), call_id.clone());
                if let Some(tool) = self.tools.remove(&key) {
                    self.replace(
                        tool.block,
                        tool_content(name, &tool.arguments, Some(result)),
                    );
                } else {
                    self.push(tool_content(name, "", Some(result)));
                }
            }
            Event::SessionArchive { archived } => self.archived = *archived,
            Event::SessionMetadata { .. }
            | Event::SessionForked(_)
            | Event::RoundCommitted { .. }
            | Event::ContextCalibrated { .. }
            | Event::ContextCompacted { .. } => {}
            Event::Usage(usage) => self.usage = Some(usage.clone()),
            Event::TurnCompleted(terminal) | Event::TurnFailed(terminal) => {
                if &self.active == turn {
                    self.active = None;
                    self.passage = None;
                }
                self.status = Status::Idle;
                let mut unfinished = Vec::new();
                self.tools.retain(|key, tool| {
                    if &key.0 == turn {
                        unfinished.push(tool.block);
                        false
                    } else {
                        true
                    }
                });
                for index in unfinished {
                    if let Content::Disclosure { title, tone, .. } = &mut self.blocks[index].content
                    {
                        if let Some(name) = title.strip_suffix(" · Running") {
                            *title = format!("{name} · Outcome unknown");
                        }
                        *tone = Tone::Muted;
                    }
                    self.touch(index);
                }
                if terminal.outcome != Outcome::Success || terminal.interrupted {
                    self.push(Content::Plain {
                        label: None,
                        text: terminal
                            .message
                            .clone()
                            .unwrap_or_else(|| "Turn ended early".into()),
                        tone: if terminal.interrupted {
                            Tone::Muted
                        } else {
                            Tone::Error
                        },
                    });
                }
            }
        }
        Ok(())
    }

    fn push(&mut self, content: Content) -> usize {
        let index = self.blocks.len();
        self.blocks.push(Block {
            id: BlockId {
                session: self.session.0.clone(),
                sequence: self.sequence,
            },
            revision: self.sequence,
            content,
        });
        self.changed.push(index);
        index
    }

    fn touch(&mut self, index: usize) {
        self.blocks[index].revision = self.sequence;
        self.changed.push(index);
    }

    fn replace(&mut self, index: usize, content: Content) {
        self.blocks[index].content = content;
        self.touch(index);
    }

    fn delta(&mut self, turn: &Option<TurnId>, kind: Passage, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some((active, last, index)) = &self.passage {
            if active == turn && *last == kind {
                let index = *index;
                match &mut self.blocks[index].content {
                    Content::Markdown(body) | Content::Disclosure { text: body, .. } => {
                        body.push_str(text)
                    }
                    Content::Plain { .. } => unreachable!(),
                }
                self.touch(index);
                return;
            }
        }
        let index = self.push(match kind {
            Passage::Text => Content::Markdown(text.into()),
            Passage::Reasoning => Content::Disclosure {
                title: "Reasoning".into(),
                text: text.into(),
                tone: Tone::Muted,
                open: false,
            },
        });
        self.passage = Some((turn.clone(), kind, index));
    }
}

fn tool_content(name: &str, arguments: &str, result: Option<&ToolResult>) -> Content {
    let mut text = if arguments.is_empty() {
        String::new()
    } else {
        format!("Arguments\n{arguments}")
    };
    let (summary, tone, open) = match result {
        None => ("Running", Tone::Muted, false),
        Some(result) => {
            if let Some(error) = &result.error {
                text.push_str(&format!("\n\n{}: {}", error.code, error.message));
            }
            if let Some(data) = &result.data {
                let data = serde_json::to_string_pretty(data).unwrap_or_default();
                text.push_str(&format!("\n\nResult\n{data}"));
            }
            if result.ok {
                ("Completed", Tone::Normal, false)
            } else {
                ("Failed", Tone::Error, true)
            }
        }
    };
    Content::Disclosure {
        title: format!("{name} · {summary}"),
        text,
        tone,
        open,
    }
}
