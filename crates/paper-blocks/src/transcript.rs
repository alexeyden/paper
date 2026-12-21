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
    pub name: String,
    pub model: String,
    pub route: paper_core::route::Route,
    pub effort: paper_core::route::Effort,
    pub preset: Option<Box<paper_core::preset::Preset>>,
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
    block_turns: Vec<Option<TurnId>>,
    event_turn: Option<TurnId>,
    changed: Vec<usize>,
    prompts: HashSet<TurnId>,
    tools: HashMap<(Option<TurnId>, ToolCallId), ToolLocation>,
    tool_group: Option<(Option<TurnId>, usize)>,
    reasoning_span: (i64, i64),
    reasoning_base_seconds: i64,
    reasoning_block: Option<(Option<TurnId>, usize)>,
    passage: Option<(Option<TurnId>, Passage, usize)>,
}

impl Transcript {
    pub fn new(session: SessionId) -> Self {
        Self {
            name: session.0.clone(),
            session,
            sequence: 0,
            before: 0,
            cwd: String::new(),
            model: String::new(),
            route: Default::default(),
            effort: Default::default(),
            preset: None,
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
            block_turns: Vec::new(),
            event_turn: None,
            changed: Vec::new(),
            prompts: HashSet::new(),
            tools: HashMap::new(),
            tool_group: None,
            reasoning_span: (0, 0),
            reasoning_base_seconds: 0,
            reasoning_block: None,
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

    pub fn block_turn(&self, index: usize) -> Option<&TurnId> {
        self.block_turns.get(index).and_then(Option::as_ref)
    }

    /// Prepend an older history projection while retaining the current block
    /// identities used by viewport anchors and saved disclosure preferences.
    /// Returns the current block's identity when older content is merged into it.
    pub fn prepend_history(&mut self, older: Transcript) -> Option<BlockId> {
        let mut older = older;
        let mut prefix = std::mem::take(&mut older.blocks);
        let same_turn = match (older.block_turns.last(), self.block_turns.first()) {
            (Some(Some(older)), Some(Some(current))) => older == current,
            _ => false,
        };
        let merge_markdown = same_turn
            && matches!(
                prefix.last().map(|block| &block.content),
                Some(Content::Markdown(_))
            )
            && matches!(
                self.blocks.first().map(|block| &block.content),
                Some(Content::Markdown(_))
            );
        let merge_activities = same_turn
            && matches!(
                prefix.last().map(|block| &block.content),
                Some(Content::ToolGroup(_))
            )
            && matches!(
                self.blocks.first().map(|block| &block.content),
                Some(Content::ToolGroup(_))
            );
        let merged = (merge_markdown || merge_activities)
            .then(|| self.blocks.first().expect("merged block").id.clone());
        if merge_activities {
            let mut earlier = prefix.pop().expect("activity prefix");
            let first = self.blocks.first_mut().expect("current activity");
            let (Content::ToolGroup(before), Content::ToolGroup(current)) =
                (&mut earlier.content, &mut first.content)
            else {
                unreachable!()
            };
            let mut calls = std::mem::take(&mut before.calls);
            calls.append(&mut current.calls);
            current.calls = calls;
            match (before.reasoning.take(), &mut current.reasoning) {
                (Some(before), Some(current)) => {
                    if !before.text.is_empty() && !current.text.is_empty() {
                        current.text.insert_str(0, "\n\n");
                    }
                    current.text.insert_str(0, &before.text);
                    current.seconds = match (before.seconds, current.seconds) {
                        (Some(before), Some(current)) => Some(before + current),
                        (before, current) => before.or(current),
                    };
                }
                (Some(before), None) => current.reasoning = Some(before),
                _ => {}
            }
            let mut images = std::mem::take(&mut earlier.image_artifacts);
            images.append(&mut first.image_artifacts);
            first.image_artifacts = images;
        } else if merge_markdown {
            let mut earlier = prefix.pop().expect("markdown prefix");
            let first = self.blocks.first_mut().expect("current markdown");
            let (Content::Markdown(before), Content::Markdown(current)) =
                (&mut earlier.content, &mut first.content)
            else {
                unreachable!()
            };
            let before = std::mem::take(before);
            current.insert_str(0, &before);
            let mut images = std::mem::take(&mut earlier.image_artifacts);
            images.append(&mut first.image_artifacts);
            first.image_artifacts = images;
        }
        let added = prefix.len();
        let mut turns = std::mem::take(&mut older.block_turns);
        if merge_activities || merge_markdown {
            turns.pop();
        }
        self.block_turns.splice(0..0, turns);
        self.blocks.splice(0..0, prefix);
        for index in [
            &mut self.question_block,
            &mut self.todo_block,
            &mut self.goal_block,
        ] {
            if let Some(index) = index {
                *index += added;
            }
        }
        for tracked in [&mut self.tool_group, &mut self.reasoning_block] {
            if let Some((_, index)) = tracked {
                *index += added;
            }
        }
        if let Some((_, _, index)) = &mut self.passage {
            *index += added;
        }
        for location in self.tools.values_mut() {
            location.block += added;
        }
        for block in self.monitors.values_mut() {
            block.index += added;
        }
        for index in self.schedules.values_mut() {
            *index += added;
        }
        self.peer_blocks = std::mem::take(&mut self.peer_blocks)
            .into_iter()
            .map(|(index, peer)| (index + added, peer))
            .collect();
        self.peer_blocks.extend(older.peer_blocks);
        self.received.extend(older.received);
        self.prompts.extend(older.prompts);
        self.before = older.before;
        self.changed = (0..self.blocks.len()).collect();
        if self.blocks.len() > 256 {
            let cutoff = self.blocks[self.blocks.len() - 256]
                .id
                .sequence
                .saturating_sub(1);
            self.trim_before(cutoff);
        }
        merged
    }

    pub fn starting_at(session: SessionId, after: u64) -> Self {
        let mut transcript = Self::new(session);
        transcript.sequence = after;
        transcript.before = after;
        transcript
    }

    pub fn metadata(&mut self, meta: &paper_core::session::SessionMeta) {
        self.cwd.clone_from(&meta.cwd);
        self.name.clone_from(&meta.name);
        self.model.clone_from(&meta.model);
        self.route.clone_from(&meta.route);
        self.effort = meta.effort;
        self.preset.clone_from(&meta.preset);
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
        self.block_turns.drain(..first);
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
            .reasoning_block
            .as_mut()
            .is_some_and(|(_, index)| !shift(index))
        {
            self.reasoning_block = None;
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

    pub fn active_tool(&self) -> Option<&ToolEntry> {
        let location = self
            .tools
            .iter()
            .filter(|((turn, _), _)| *turn == self.active)
            .map(|(_, location)| location)
            .max_by_key(|location| (location.block, location.call))?;
        let Content::ToolGroup(group) = &self.blocks.get(location.block)?.content else {
            return None;
        };
        group.calls.get(location.call)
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
        self.event_turn.clone_from(turn);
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
            Event::SessionPreset(preset) => {
                self.preset.clone_from(preset);
                if let Some(preset) = preset {
                    self.model.clone_from(&preset.main.selection.model);
                    self.route.clone_from(&preset.main.selection.route);
                    self.effort = preset.main.effort;
                }
            }
            Event::SessionEffort(effort) => self.effort = *effort,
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
                let text = Self::question_text(question, None);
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
                    use paper_core::question::Resolution::*;
                    let (label, answers) = match resolution {
                        Answered { answers } => ("Answered", Some(answers.as_slice())),
                        TimedOut => ("Question timed out", None),
                        Cancelled => ("Question cancelled", None),
                    };
                    self.close_question(label, answers);
                    self.status = Status::Busy;
                }
            }
            Event::TurnStarted {} => {
                self.active.clone_from(turn);
                self.passage = None;
                self.reasoning_block = None;
                self.reasoning_base_seconds = 0;
                self.tool_group = None;
            }
            Event::TextDelta { text } => self.text_delta(turn, text),
            Event::ImageArtifact {
                first_text_seq,
                source,
                path,
            } => self.image_artifact(*first_text_seq, source, path),
            Event::ReasoningDelta { text } if !text.is_empty() => {
                self.reasoning_delta(turn, text, record.at.timestamp_millis());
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
                            arguments: tool_arguments(arguments),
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
            Event::SessionMetadata { name, .. } => self.name.clone_from(name),
            Event::TodoChanged { .. }
            | Event::GoalRequestStarted { .. }
            | Event::QuestionContinued {}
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
                    self.close_question("Question closed", None);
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

    pub fn show_question(&mut self, widget: paper_ui::sheet::QuestionWidget) -> usize {
        let content = Content::Question(widget);
        if let Some(index) = self.question_block {
            if self.blocks[index].content != content {
                self.replace(index, content);
            }
            index
        } else {
            // A paged attach can carry the pending question separately from the events.
            let index = self.push(content);
            self.question_block = Some(index);
            index
        }
    }

    fn question_text(
        question: &paper_core::question::WaitingQuestion,
        answers: Option<&[Value]>,
    ) -> String {
        question
            .questions
            .iter()
            .enumerate()
            .map(|(i, q)| {
                let detail = match answers.and_then(|items| items.get(i)) {
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Array(items)) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                    _ => q.choices.join(" / "),
                };
                let mut line = format!("{}. {}", i + 1, q.prompt);
                if !detail.is_empty() {
                    line.push_str("\n   ");
                    line.push_str(&detail);
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn close_question(&mut self, title: &str, answers: Option<&[Value]>) {
        if let (Some(question), Some(index)) = (self.question.take(), self.question_block.take()) {
            self.replace(
                index,
                Content::Plain {
                    label: Some(title.into()),
                    text: Self::question_text(&question, answers),
                    tone: Tone::Normal,
                },
            );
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
        self.block_turns.push(self.event_turn.clone());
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
        if let Some((active, Passage::Reasoning, index)) = self.passage.take() {
            if &active == turn && index + 1 == self.blocks.len() {
                let Content::ToolGroup(group) = &mut self.blocks[index].content else {
                    unreachable!()
                };
                let call = group.calls.len();
                group.calls.push(entry);
                self.touch(index);
                self.tool_group = Some((turn.clone(), index));
                self.reasoning_block = Some((turn.clone(), index));
                return ToolLocation { block: index, call };
            }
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
                self.reasoning_block = Some((turn.clone(), block));
                return ToolLocation { block, call };
            }
        }
        let block = self.push(Content::ToolGroup(ToolGroup {
            calls: vec![entry],
            reasoning: None,
        }));
        self.tool_group = Some((turn.clone(), block));
        self.reasoning_block = Some((turn.clone(), block));
        ToolLocation { block, call: 0 }
    }

    fn reasoning_delta(&mut self, turn: &Option<TurnId>, text: &str, at: i64) {
        if let Some((active, Passage::Reasoning, index)) = &self.passage {
            if active == turn {
                let index = *index;
                self.reasoning_span.1 = at;
                let elapsed = (self.reasoning_span.1 - self.reasoning_span.0).max(0) / 1000;
                let seconds = self.reasoning_base_seconds + elapsed.max(1);
                let Content::ToolGroup(group) = &mut self.blocks[index].content else {
                    unreachable!()
                };
                let reasoning = group.reasoning.as_mut().expect("reasoning passage");
                reasoning.text.push_str(text);
                reasoning.seconds = Some(seconds);
                self.touch(index);
                return;
            }
        }
        // A provider may finish a fragmented reasoning passage after visible
        // text. Reattach it without counting the intervening text time.
        if self.merge_late_reasoning(turn, text, at) {
            return;
        }

        self.reasoning_span = (at, at);
        let existing = self.tool_group.as_ref().and_then(|(active, index)| {
            (active == turn && index + 1 == self.blocks.len()).then_some(*index)
        });
        let new = existing.is_none();
        let index = existing.unwrap_or_else(|| {
            self.push(Content::ToolGroup(ToolGroup {
                calls: Vec::new(),
                reasoning: None,
            }))
        });
        let Content::ToolGroup(group) = &mut self.blocks[index].content else {
            unreachable!()
        };
        let previous = group
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.seconds)
            .unwrap_or(0);
        if let Some(reasoning) = &mut group.reasoning {
            if !reasoning.text.is_empty() {
                reasoning.text.push_str("\n\n");
            }
            reasoning.text.push_str(text);
            reasoning.seconds = Some(previous + 1);
        } else {
            group.reasoning = Some(ToolReasoning {
                text: text.into(),
                seconds: Some(1),
            });
        }
        self.reasoning_base_seconds = previous;
        if !new {
            self.touch(index);
        }
        self.tool_group = Some((turn.clone(), index));
        self.reasoning_block = Some((turn.clone(), index));
        self.passage = Some((turn.clone(), Passage::Reasoning, index));
    }

    fn merge_late_reasoning(&mut self, turn: &Option<TurnId>, text: &str, at: i64) -> bool {
        if !matches!(&self.passage, Some((active, Passage::Text, _)) if active == turn) {
            return false;
        }
        let Some((active, index)) = &self.reasoning_block else {
            return false;
        };
        if active != turn {
            return false;
        }
        let index = *index;
        let Content::ToolGroup(group) = &mut self.blocks[index].content else {
            return false;
        };
        let previous = group
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.seconds)
            .unwrap_or(0);
        if let Some(reasoning) = &mut group.reasoning {
            reasoning.text.push_str(text);
        } else {
            group.reasoning = Some(ToolReasoning {
                text: text.into(),
                seconds: Some(1),
            });
        }
        self.reasoning_base_seconds = previous;
        self.reasoning_span = (at, at);
        self.touch(index);
        self.passage = Some((turn.clone(), Passage::Reasoning, index));
        true
    }

    fn tool_entry(&mut self, location: &ToolLocation) -> &mut ToolEntry {
        let Content::ToolGroup(group) = &mut self.blocks[location.block].content else {
            unreachable!()
        };
        &mut group.calls[location.call]
    }

    fn text_delta(&mut self, turn: &Option<TurnId>, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some((active, Passage::Text, index)) = &self.passage {
            if active == turn {
                let index = *index;
                let Content::Markdown(body) = &mut self.blocks[index].content else {
                    unreachable!()
                };
                body.push_str(text);
                self.touch(index);
                return;
            }
        }
        let index = self.push(Content::Markdown(text.into()));
        self.passage = Some((turn.clone(), Passage::Text, index));
    }
}

fn tool_arguments(arguments: &Value) -> Option<String> {
    let object = arguments.as_object()?;
    (!object.is_empty()).then(|| human_object(object))
}

fn human_object(object: &serde_json::Map<String, Value>) -> String {
    const ORDER: &[&str] = &[
        "path",
        "command",
        "query",
        "url",
        "pattern",
        "old_string",
        "new_string",
        "content",
        "text",
        "prompt",
        "start_line",
        "limit",
        "timeout",
        "stdout",
        "stderr",
        "exit_code",
    ];
    let mut keys = ORDER
        .iter()
        .filter(|key| object.contains_key(**key))
        .map(|key| (*key).to_owned())
        .collect::<Vec<_>>();
    let mut remaining = object
        .keys()
        .filter(|key| !ORDER.contains(&key.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    remaining.sort();
    keys.extend(remaining);
    keys.iter()
        .filter_map(|key| object.get(key).map(|value| human_field(key, value)))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn human_field(key: &str, value: &Value) -> String {
    let label = match key {
        "id" => "ID".into(),
        "url" => "URL".into(),
        "cwd" => "Working directory".into(),
        "old_string" => "Find".into(),
        "new_string" => "Replace".into(),
        "start_line" => "First line".into(),
        "timeout" => "Timeout (seconds)".into(),
        "stdout" => "Standard output".into(),
        "stderr" => "Standard error".into(),
        "exit_code" => "Exit code".into(),
        "lines" => "Content".into(),
        _ => {
            let words = key.replace('_', " ");
            let mut chars = words.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        }
    };
    match value {
        Value::String(text) if !text.contains('\n') && text.len() <= 160 => {
            format!("{label}: {}", if text.is_empty() { "—" } else { text })
        }
        Value::Number(_) | Value::Bool(_) => format!("{label}: {}", human_value(value)),
        _ => format!("{label}:\n{}", indent(&human_value(value))),
    }
}

fn human_value(value: &Value) -> String {
    match value {
        Value::Null => "—".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Object(_) | Value::Array(_) => human_value(item),
                _ => format!("- {}", human_value(item)),
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        Value::Object(object) => human_object(object),
    }
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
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
    let error = result
        .error
        .as_ref()
        .map(|error| format!("Error ({}): {}", error.code, error.message));
    let data = result.data.as_ref().map(human_value);
    match (error, data) {
        (Some(error), Some(data)) => Some(format!("{error}\n\n{data}")),
        (Some(error), None) => Some(error),
        (None, Some(data)) => Some(data),
        (None, None) => None,
    }
}
