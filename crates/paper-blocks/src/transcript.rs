use paper_core::{
    event::{Event, Outcome, Record, Status, Usage},
    ids::{MonitorId, ScheduleId, SessionId, ToolCallId, TurnId},
    rpc::Attached,
    tool::ToolResult,
};
use paper_ui::sheet::{
    Block, BlockId, Content, Tone, ToolEntry, ToolGroup, ToolReasoning, ToolStatus,
};
use serde_json::Value;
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

#[derive(Clone)]
struct ToolLocation {
    block: usize,
    call: usize,
}

#[derive(Clone)]
struct MonitorBlock {
    index: usize,
    name: String,
    signalled: bool,
}

#[derive(Clone)]
pub struct PeerReference {
    pub sender: SessionId,
    pub message: paper_core::ids::MessageId,
    pub reply_to: Option<paper_core::ids::MessageId>,
}

#[derive(Clone)]
pub struct Transcript {
    pub session: SessionId,
    pub sequence: u64,
    pub before: u64,
    pub cwd: String,
    pub model: String,
    pub route: paper_core::route::Route,
    pub status: Status,
    pub archived: bool,
    pub active: Option<TurnId>,
    pub usage: Option<Usage>,
    pub question: Option<paper_core::question::WaitingQuestion>,
    received: HashSet<paper_core::ids::MessageId>,
    pub peer_blocks: HashMap<usize, PeerReference>,
    question_block: Option<usize>,
    todo_block: Option<usize>,
    goal_block: Option<usize>,
    goal: Option<paper_core::work::Goal>,
    monitors: HashMap<MonitorId, MonitorBlock>,
    schedules: HashMap<ScheduleId, usize>,
    blocks: Vec<Block>,
    changed: Vec<usize>,
    prompts: HashSet<TurnId>,
    tools: HashMap<(Option<TurnId>, ToolCallId), ToolLocation>,
    tool_group: Option<(Option<TurnId>, usize)>,
    reasoning_span: (i64, i64),
    passage: Option<(Option<TurnId>, Passage, usize)>,
}

impl Transcript {
    pub fn new(session: SessionId) -> Self {
        Self {
            session,
            sequence: 0,
            before: 0,
            cwd: String::new(),
            model: String::new(),
            route: Default::default(),
            status: Status::Idle,
            archived: false,
            active: None,
            usage: None,
            question: None,
            received: HashSet::new(),
            peer_blocks: HashMap::new(),
            question_block: None,
            todo_block: None,
            goal_block: None,
            goal: None,
            monitors: HashMap::new(),
            schedules: HashMap::new(),
            blocks: Vec::new(),
            changed: Vec::new(),
            prompts: HashSet::new(),
            tools: HashMap::new(),
            tool_group: None,
            reasoning_span: (0, 0),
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

    pub fn starting_at(session: SessionId, after: u64) -> Self {
        let mut transcript = Self::new(session);
        transcript.sequence = after;
        transcript.before = after;
        transcript
    }

    pub fn metadata(&mut self, meta: &paper_core::session::SessionMeta) {
        self.cwd.clone_from(&meta.cwd);
        self.model.clone_from(&meta.model);
        self.route.clone_from(&meta.route);
        self.archived = meta.archived;
    }

    pub fn trim_before(&mut self, after: u64) {
        let first = self
            .blocks
            .partition_point(|block| block.id.sequence <= after);
        // Keep the text currently streaming, even when it began before the new window.
        let first = self
            .passage
            .as_ref()
            .map_or(first, |(_, _, i)| (*i).min(first));
        let first = first.min(self.blocks.len().saturating_sub(1));
        self.before = self
            .blocks
            .get(first)
            .map_or(after, |block| {
                after.min(block.id.sequence.saturating_sub(1))
            })
            .max(self.before);
        if first == 0 {
            return;
        }
        self.blocks.drain(..first);
        let shift = |index: &mut usize| {
            if let Some(new) = index.checked_sub(first) {
                *index = new;
                true
            } else {
                false
            }
        };
        for index in [
            &mut self.question_block,
            &mut self.todo_block,
            &mut self.goal_block,
        ] {
            *index = index.and_then(|index| index.checked_sub(first));
        }
        self.monitors.retain(|_, block| shift(&mut block.index));
        self.schedules.retain(|_, index| shift(index));
        self.tools.retain(|_, tool| shift(&mut tool.block));
        if self
            .tool_group
            .as_mut()
            .is_some_and(|(_, index)| !shift(index))
        {
            self.tool_group = None;
        }
        if self
            .passage
            .as_mut()
            .is_some_and(|(_, _, index)| !shift(index))
        {
            self.passage = None;
        }
        self.peer_blocks = std::mem::take(&mut self.peer_blocks)
            .into_iter()
            .filter_map(|(index, peer)| index.checked_sub(first).map(|new| (new, peer)))
            .collect();
        self.received = self
            .peer_blocks
            .values()
            .map(|peer| peer.message.clone())
            .collect();
        self.prompts.retain(|id| self.active.as_ref() == Some(id));
        self.changed = (0..self.blocks.len()).collect();
    }

    pub fn live_activity(&self) -> Option<&'static str> {
        if self.question.is_some() || self.status == Status::Waiting || !self.tools.is_empty() {
            return None;
        }
        Some(match &self.passage {
            Some((turn, Passage::Text, _)) if turn.is_some() && *turn == self.active => {
                "Responding…"
            }
            _ => "Thinking…",
        })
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
            Event::SessionCreated { cwd, model, route } => {
                self.cwd.clone_from(cwd);
                self.model.clone_from(model);
                self.route = route.clone().unwrap_or_default();
            }
            Event::SessionSelection(selection) => {
                self.model.clone_from(&selection.model);
                self.route.clone_from(&selection.route);
            }
            Event::SessionStatus { status } => self.status = *status,
            Event::PeerReceived(msg) => {
                if !self.received.insert(msg.id.clone()) {
                    return Ok(());
                }
                self.passage = None;
                self.peer_blocks.insert(
                    self.blocks.len(),
                    PeerReference {
                        sender: msg.from.clone(),
                        message: msg.id.clone(),
                        reply_to: msg.reply_to.clone(),
                    },
                );
                let kind = match msg.origin.as_str() {
                    "model" => "Subagent update",
                    "result" => "Agent result",
                    "wait" => "Agent notification",
                    _ => "Session message",
                };
                let title = format!("{kind} · {}", msg.summary);
                if matches!(msg.origin.as_str(), "model" | "result") {
                    self.push(Content::Activity {
                        icon: "↳",
                        title,
                        text: msg.body.clone(),
                    });
                } else {
                    self.push(Content::Disclosure {
                        title,
                        text: msg.body.clone(),
                        open: msg.body.len() < 1024,
                        tone: Tone::Normal,
                    });
                }
            }
            Event::ClaimWarning { owner, path } => {
                self.passage = None;
                self.push(Content::Plain {
                    label: Some("Claim overlap".into()),
                    text: format!("{} · {}", owner.0, path),
                    tone: Tone::Normal,
                });
            }
            Event::PeerIncorporated { .. }
            | Event::ChildPolicy(_)
            | Event::InputAccepted {
                source: paper_core::schedule::InputSource::Message { .. },
                ..
            } => {}
            Event::InputAccepted {
                source: paper_core::schedule::InputSource::Monitor { .. },
                ..
            } => {
                if let Some(turn) = turn {
                    self.prompts.insert(turn.clone());
                }
            }
            Event::UserPrompt { text }
            | Event::PromptAccepted { text, .. }
            | Event::InputAccepted { text, .. } => {
                if let Event::InputAccepted {
                    source:
                        paper_core::schedule::InputSource::Schedule {
                            schedule_id,
                            intended_at,
                            next_due,
                            ..
                        },
                    ..
                } = &record.event
                {
                    if let Some(&index) = self.schedules.get(schedule_id) {
                        self.replace(
                            index,
                            Content::Activity {
                                icon: "◷",
                                title: if next_due.is_some() {
                                    "Schedule fired"
                                } else {
                                    "One-shot fired"
                                }
                                .into(),
                                text: format!(
                                    "{}\nFired {}{}\n{text}",
                                    schedule_id.0,
                                    intended_at.to_rfc3339(),
                                    next_due.as_ref().map_or_else(String::new, |time| format!(
                                        "\nNext {}",
                                        time.to_rfc3339()
                                    ))
                                ),
                            },
                        );
                    }
                }
                if turn
                    .as_ref()
                    .is_none_or(|turn| self.prompts.insert(turn.clone()))
                {
                    self.passage = None;
                    let content = match &record.event {
                        Event::InputAccepted {
                            source: paper_core::schedule::InputSource::Schedule { intended_at, .. },
                            ..
                        } => Content::Activity {
                            icon: "◷",
                            title: format!(
                                "Scheduled · {}",
                                text.trim().lines().next().unwrap_or_default()
                            ),
                            text: format!("{}\n{text}", intended_at.to_rfc3339()),
                        },
                        Event::InputAccepted {
                            source: paper_core::schedule::InputSource::Session { origin, .. },
                            ..
                        } => Content::Plain {
                            label: Some(format!("Session {}", origin.0)),
                            text: text.clone(),
                            tone: Tone::Normal,
                        },
                        _ => Content::User(text.clone()),
                    };
                    self.push(content);
                }
            }
            Event::TodoChanged { version: 1, items } => {
                self.passage = None;
                let text = items
                    .iter()
                    .map(|item| {
                        use paper_core::work::TodoStatus::*;
                        let mark = match item.status {
                            Pending => "○",
                            InProgress => "◐",
                            Completed => "●",
                        };
                        format!("{mark} {}", item.text)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let content = Content::Disclosure {
                    title: "Checklist".into(),
                    text,
                    tone: Tone::Normal,
                    open: true,
                };
                if let Some(index) = self.todo_block {
                    self.replace(index, content);
                } else {
                    self.todo_block = Some(self.push(content));
                }
            }
            Event::GoalChanged(goal) => {
                self.goal = Some(goal.clone());
                self.show_goal();
            }
            Event::GoalRequestCharged {
                goal_id,
                tokens,
                estimated,
                ..
            } => {
                if let Some(goal) = self.goal.as_mut().filter(|goal| &goal.id == goal_id) {
                    goal.charge(*tokens, *estimated);
                    self.show_goal();
                }
            }
            Event::ScheduleChanged { id, schedule } => {
                self.passage = None;
                let content = Content::Activity {
                    icon: "◷",
                    title: if schedule.is_some() {
                        "Schedule created"
                    } else {
                        "Schedule deleted"
                    }
                    .into(),
                    text: schedule.as_ref().map_or_else(
                        || id.0.clone(),
                        |schedule| {
                            format!(
                                "{}\n{} · {}\n{}",
                                id.0,
                                schedule.next_due.to_rfc3339(),
                                schedule.timezone,
                                schedule.prompt
                            )
                        },
                    ),
                };
                if let Some(&index) = self.schedules.get(id) {
                    self.replace(index, content);
                } else {
                    let index = self.push(content);
                    self.schedules.insert(id.clone(), index);
                }
            }
            Event::MonitorChanged(monitor) => {
                use paper_core::monitor::MonitorStatus::*;
                self.passage = None;
                let state = match monitor.task_status() {
                    Running => "Running",
                    Exited => "Completed",
                    Failed => "Failed",
                    Interrupted => "Interrupted",
                    Cancelled => "Cancelled",
                };
                let title = format!("{} · {state}", monitor.name);
                let mut details = String::new();
                if monitor.dropped_bytes > 0 || monitor.dropped_lines > 0 {
                    details = format!(
                        "\nOutput truncated ({} bytes, {} lines omitted)",
                        monitor.dropped_bytes, monitor.dropped_lines
                    );
                }
                if let Some(code) = monitor.exit_code {
                    details.push_str(&format!("\nExit code {code}"));
                }
                if let Some(detail) = &monitor.detail {
                    details.push_str(&format!("\n{detail}"));
                }
                if let Some(block) = self.monitors.get(&monitor.id) {
                    let index = block.index;
                    if let Content::Activity {
                        title: existing,
                        text,
                        ..
                    } = &mut self.blocks[index].content
                    {
                        if !block.signalled {
                            *existing = title;
                        }
                        text.push_str(&details);
                    }
                    self.touch(index);
                } else {
                    let index = self.push(Content::Activity {
                        icon: "◇",
                        title,
                        text: format!("{}{}", monitor.id.0, details),
                    });
                    self.monitors.insert(
                        monitor.id.clone(),
                        MonitorBlock {
                            index,
                            name: monitor.name.clone(),
                            signalled: false,
                        },
                    );
                }
            }
            Event::MonitorFinished { id, outcome } => {
                if let Some(block) = self.monitors.get_mut(id).filter(|block| !block.signalled) {
                    block.signalled = true;
                    let index = block.index;
                    if let Content::Activity { title, text, .. } = &mut self.blocks[index].content {
                        let state = if outcome.ok { "Completed" } else { "Failed" };
                        *title = format!("{} · {state}", block.name);
                        if let Some(detail) = &outcome.detail {
                            text.push('\n');
                            text.push_str(detail);
                        }
                    }
                    self.touch(index);
                }
            }
            Event::MonitorProgress { .. } | Event::MonitorTail { .. } => {}
            Event::MonitorOutput { id, lines } => {
                if let Some(block) = self.monitors.get(id) {
                    let index = block.index;
                    if let Content::Activity { text, .. } = &mut self.blocks[index].content {
                        for line in lines {
                            text.push_str(&format!(
                                "\n[{}] {}{}",
                                line.stream,
                                line.text,
                                if line.truncated { " …" } else { "" }
                            ));
                        }
                    }
                    self.touch(index);
                }
            }
            Event::QuestionWaiting(question) => {
                self.status = Status::Waiting;
                self.question = Some(question.clone());
                self.passage = None;
                let text = question
                    .questions
                    .iter()
                    .enumerate()
                    .map(|(i, q)| {
                        format!(
                            "{}. {}{}",
                            i + 1,
                            q.prompt,
                            if q.choices.is_empty() {
                                String::new()
                            } else {
                                format!("\n   {}", q.choices.join(" / "))
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.question_block = Some(self.push(Content::Plain {
                    label: Some("Waiting for your answer".into()),
                    text,
                    tone: Tone::Normal,
                }));
            }
            Event::QuestionResolved { id, resolution } => {
                if self
                    .question
                    .as_ref()
                    .is_some_and(|question| question.id == *id)
                {
                    let label = match resolution {
                        paper_core::question::Resolution::Answered { .. } => "Answered",
                        paper_core::question::Resolution::TimedOut => "Question timed out",
                        paper_core::question::Resolution::Cancelled => "Question cancelled",
                    };
                    self.close_question(label);
                    self.status = Status::Busy;
                }
            }
            Event::TurnStarted {} => {
                self.active.clone_from(turn);
                self.passage = None;
                self.tool_group = None;
            }
            Event::TextDelta { text } => self.delta(turn, Passage::Text, text),
            Event::ImageArtifact {
                first_text_seq,
                source,
                path,
            } => self.image_artifact(*first_text_seq, source, path),
            Event::ReasoningDelta { text } if !text.is_empty() => {
                let at = record.at.timestamp_millis();
                if matches!(&self.passage, Some((active, Passage::Reasoning, _)) if active == turn)
                {
                    self.reasoning_span.1 = at;
                } else {
                    self.reasoning_span = (at, at);
                }
                self.delta(turn, Passage::Reasoning, text);
            }
            Event::ReasoningDelta { .. } => {}
            Event::ToolStarted {
                call_id,
                name,
                arguments,
            } => {
                let key = (turn.clone(), call_id.clone());
                if !self.tools.contains_key(&key) {
                    let location = self.append_tool(
                        turn,
                        ToolEntry {
                            name: name.clone(),
                            path: arguments["path"].as_str().map(str::to_owned),
                            preview: tool_preview(name, arguments),
                            arguments: serde_json::to_string_pretty(arguments).ok(),
                            output: None,
                            status: ToolStatus::Running,
                        },
                    );
                    self.tools.insert(key, location);
                }
            }
            Event::ToolCompleted {
                call_id,
                name,
                result,
            } => {
                let key = (turn.clone(), call_id.clone());
                let status = if result.ok {
                    ToolStatus::Completed
                } else {
                    ToolStatus::Failed
                };
                let output = tool_output(result);
                if let Some(location) = self.tools.remove(&key) {
                    let entry = self.tool_entry(&location);
                    entry.status = status;
                    entry.output = output;
                    self.touch(location.block);
                } else {
                    self.append_tool(
                        turn,
                        ToolEntry {
                            name: name.clone(),
                            path: None,
                            preview: None,
                            arguments: None,
                            output,
                            status,
                        },
                    );
                }
            }
            Event::SessionArchive { archived } => self.archived = *archived,
            Event::TodoChanged { .. }
            | Event::GoalRequestStarted { .. }
            | Event::QuestionContinued {}
            | Event::SessionMetadata { .. }
            | Event::SessionEffort(_)
            | Event::SessionForked(_)
            | Event::RoundCommitted { .. }
            | Event::OpenAiReplay { .. }
            | Event::ContextCalibrated { .. }
            | Event::ScheduleCount { .. }
            | Event::RateLimit { .. }
            | Event::ContextCompacted { .. } => {}
            Event::Usage(usage) => self.usage = Some(usage.clone()),
            Event::TurnCompleted(terminal) | Event::TurnFailed(terminal) => {
                if &self.active == turn {
                    self.close_question("Question closed");
                    self.active = None;
                    self.passage = None;
                }
                self.status = Status::Idle;
                if self
                    .tool_group
                    .as_ref()
                    .is_some_and(|(active, _)| active == turn)
                {
                    self.tool_group = None;
                }
                let mut unfinished = Vec::new();
                self.tools.retain(|key, tool| {
                    if &key.0 == turn {
                        unfinished.push(ToolLocation {
                            block: tool.block,
                            call: tool.call,
                        });
                        false
                    } else {
                        true
                    }
                });
                for location in unfinished {
                    self.tool_entry(&location).status = ToolStatus::Unknown;
                    self.touch(location.block);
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

    fn show_goal(&mut self) {
        use paper_core::work::GoalStatus::*;
        self.passage = None;
        let goal = self.goal.as_ref().expect("current goal");
        let status = match goal.status {
            Active => "Active",
            Completed => "Completed",
            Cleared => "Cleared",
            BudgetExhausted => "Budget exhausted",
        };
        let budget = goal
            .token_budget
            .map_or(String::new(), |limit| format!(" / {limit}"));
        let overrun = if goal.overrun() > 0 {
            format!("\n{} tokens over budget", goal.overrun())
        } else {
            String::new()
        };
        let content = Content::Disclosure {
            title: format!("Goal · {status}"),
            text: format!(
                "{}\n{}{} tokens used ({} estimated){overrun}",
                goal.text, goal.tokens_used, budget, goal.estimated_tokens
            ),
            tone: Tone::Normal,
            open: true,
        };
        if let Some(index) = self.goal_block {
            self.replace(index, content);
        } else {
            self.goal_block = Some(self.push(content));
        }
    }

    fn close_question(&mut self, title: &str) {
        self.question = None;
        if let Some(index) = self.question_block.take() {
            if let Content::Plain { label, .. } = &mut self.blocks[index].content {
                *label = Some(title.into());
            }
            self.touch(index);
        }
    }

    pub fn image_artifact(&mut self, first_text_seq: u64, source: &str, path: &str) {
        if paper_core::artifact::relative_path(path).is_none() {
            return;
        }
        let destination = format!("{}{path}", paper_core::artifact::URL_PREFIX);
        let start = self
            .blocks
            .partition_point(|block| block.id.sequence < first_text_seq);
        for index in start..self.blocks.len() {
            let Content::Markdown(text) = &self.blocks[index].content else {
                continue;
            };
            if text.contains("![") {
                self.blocks[index]
                    .image_artifacts
                    .push((source.to_owned(), destination.clone()));
                self.touch(index);
            }
        }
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
            image_artifacts: Vec::new(),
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

    fn append_tool(&mut self, turn: &Option<TurnId>, entry: ToolEntry) -> ToolLocation {
        if let Some((index, reasoning)) = self.take_reasoning(turn) {
            self.replace(
                index,
                Content::ToolGroup(ToolGroup {
                    calls: vec![entry],
                    reasoning: Some(reasoning),
                }),
            );
            self.tool_group = Some((turn.clone(), index));
            return ToolLocation {
                block: index,
                call: 0,
            };
        }
        if let Some((active, index)) = &self.tool_group {
            let block = *index;
            if active == turn && block + 1 == self.blocks.len() {
                let Content::ToolGroup(group) = &mut self.blocks[block].content else {
                    unreachable!()
                };
                let call = group.calls.len();
                group.calls.push(entry);
                self.touch(block);
                return ToolLocation { block, call };
            }
        }
        let block = self.push(Content::ToolGroup(ToolGroup {
            calls: vec![entry],
            reasoning: None,
        }));
        self.tool_group = Some((turn.clone(), block));
        ToolLocation { block, call: 0 }
    }

    /// Replaces a reasoning passage that directly precedes a tool call with
    /// the tool group carrying its transcription.
    fn take_reasoning(&mut self, turn: &Option<TurnId>) -> Option<(usize, ToolReasoning)> {
        let (active, kind, index) = self.passage.take()?;
        if kind != Passage::Reasoning || &active != turn || index + 1 != self.blocks.len() {
            return None;
        }
        let Content::Disclosure { text, .. } = &mut self.blocks[index].content else {
            return None;
        };
        let seconds = (self.reasoning_span.1 - self.reasoning_span.0).max(0) / 1000;
        Some((
            index,
            ToolReasoning {
                text: std::mem::take(text),
                seconds: Some(seconds.max(1)),
            },
        ))
    }

    fn tool_entry(&mut self, location: &ToolLocation) -> &mut ToolEntry {
        let Content::ToolGroup(group) = &mut self.blocks[location.block].content else {
            unreachable!()
        };
        &mut group.calls[location.call]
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
                    Content::Activity { .. }
                    | Content::User(_)
                    | Content::Plain { .. }
                    | Content::ToolGroup(_) => {
                        unreachable!()
                    }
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

fn tool_preview(name: &str, arguments: &Value) -> Option<String> {
    let keys: &[&str] = if name.starts_with("shell.") {
        &["command", "url", "action"]
    } else {
        &[
            "path", "pattern", "url", "query", "name", "summary", "to", "model", "action",
            "prompt", "text", "id",
        ]
    };
    // Tool events already contain the daemon's redacted arguments.
    let argument = keys
        .iter()
        .filter_map(|key| arguments[*key].as_str())
        .chain(arguments["questions"][0]["prompt"].as_str())
        .chain(arguments["items"][0]["text"].as_str())
        .find(|value| !value.trim().is_empty())?;
    let words = argument.split_whitespace().enumerate();
    let preview: String = words
        .flat_map(|(index, word)| (index > 0).then_some(' ').into_iter().chain(word.chars()))
        .take(53)
        .collect();
    Some(paper_ui::layout::elide(&preview, 52))
}

fn tool_output(result: &ToolResult) -> Option<String> {
    let data = result
        .data
        .as_ref()
        .and_then(|data| serde_json::to_string_pretty(data).ok());
    match (&result.error, data) {
        (Some(error), Some(data)) => Some(format!("{}: {}\n\n{data}", error.code, error.message)),
        (Some(error), None) => Some(format!("{}: {}", error.code, error.message)),
        (None, data) => data,
    }
}
