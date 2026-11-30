use crate::history::{History, Memory};
use paper_core::{
    event::{Event, Outcome, Record, RoundTool, Status, Terminal, Usage},
    ids::{GoalId, MonitorId, QuestionId, SessionId, ToolCallId, TurnId},
    monitor::{Monitor, MonitorStatus},
    question::{Resolution, WaitingQuestion},
    session::SessionMeta,
    work::{Goal, TodoItem},
};
use paper_session::{atomic_write, Catalog, IndexedSession, Journal, LEGACY_RECORD_BYTES};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::Path,
};

pub(crate) struct Stored {
    pub journal: Journal,
    pub meta: SessionMeta,
    recovery: Recovery,
    rebuild: bool,
}

#[derive(Serialize, Deserialize)]
struct Recovery {
    active: Option<OpenTurn>,
    #[serde(default)]
    todos: Vec<TodoItem>,
    #[serde(default)]
    monitors: HashMap<MonitorId, Monitor>,
    #[serde(default)]
    goal: Option<Goal>,
    #[serde(default)]
    usage: Option<Usage>,
    memory: Option<Memory>,
    prompt_ratio: Option<f64>,
    #[serde(default = "SessionId::fresh")]
    cursor_token: SessionId,
}

impl Default for Recovery {
    fn default() -> Self {
        Self {
            active: None,
            todos: Vec::new(),
            monitors: HashMap::new(),
            goal: None,
            usage: Some(Usage::default()),
            memory: None,
            prompt_ratio: None,
            cursor_token: SessionId::fresh(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct OpenTurn {
    id: Option<TurnId>,
    tools: HashSet<ToolCallId>,
    #[serde(default)]
    waiting: Option<Waiting>,
    #[serde(default)]
    request: Option<GoalRequest>,
    #[serde(default)]
    goal_id: Option<GoalId>,
}

#[derive(Serialize, Deserialize)]
struct GoalRequest {
    seq: u64,
    goal_id: GoalId,
    estimate: u64,
    #[serde(default)]
    exact: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Waiting {
    pub question: WaitingQuestion,
    pub resolution: Option<Resolution>,
    pub ask_completed: bool,
    #[serde(default)]
    pub resumed_tools: Vec<RoundTool>,
    #[serde(default)]
    pub round_committed: bool,
}

impl Stored {
    pub fn monitors(&self) -> &HashMap<MonitorId, Monitor> {
        &self.recovery.monitors
    }

    pub fn interrupt_monitors(&mut self) -> io::Result<()> {
        let running: Vec<_> = self
            .monitors()
            .values()
            .filter(|monitor| monitor.status == MonitorStatus::Running)
            .cloned()
            .collect();
        for mut monitor in running {
            monitor.status = MonitorStatus::Interrupted;
            let record = self.journal.append(None, Event::MonitorChanged(monitor))?;
            self.journal.sync()?;
            self.record(&record)?;
        }
        Ok(())
    }

    pub fn turn_goal(&self) -> Option<&GoalId> {
        self.recovery.active.as_ref()?.goal_id.as_ref()
    }
    pub fn todos(&self) -> &[TodoItem] {
        &self.recovery.todos
    }
    pub fn usage(&self) -> &Usage {
        self.recovery
            .usage
            .as_ref()
            .expect("initialized from journal")
    }
    pub fn goal(&self) -> Option<&Goal> {
        self.recovery.goal.as_ref()
    }
    pub fn unfinished_charge(&self) -> Option<Event> {
        let request = self.recovery.active.as_ref()?.request.as_ref()?;
        Some(Event::GoalRequestCharged {
            request_seq: request.seq,
            goal_id: request.goal_id.clone(),
            tokens: request.exact.unwrap_or(request.estimate),
            estimated: request.exact.is_none(),
        })
    }

    pub fn waiting(&self) -> Option<(&TurnId, &Waiting)> {
        let turn = self.recovery.active.as_ref()?;
        Some((turn.id.as_ref()?, turn.waiting.as_ref()?))
    }

    pub fn resolution(&self, id: &QuestionId) -> io::Result<Option<Resolution>> {
        let floor = self
            .meta
            .provenance
            .as_ref()
            .map_or(0, |source| source.through_seq);
        let mut through = self.journal.watermark();
        while through > floor {
            let mut after = through.saturating_sub(128).max(floor);
            let first = after;
            while after < through {
                for record in self.journal.page(after, through, LEGACY_RECORD_BYTES)? {
                    if let Event::QuestionResolved {
                        id: resolved,
                        resolution,
                    } = record.event
                    {
                        if &resolved == id {
                            return Ok(Some(resolution));
                        }
                    }
                    after = record.seq;
                }
            }
            through = first;
        }
        Ok(None)
    }

    pub fn load(state: &Path, id: SessionId, index: Option<IndexedSession>) -> io::Result<Self> {
        let index = index.filter(|index| index.meta.id == id).and_then(|index| {
            let recovery: Recovery = serde_json::from_value(index.recovery).ok()?;
            recovery.usage.as_ref()?;
            let seq = index.journal.seq;
            Some((index.journal, (index.meta, recovery, seq)))
        });
        let (journal, reused) =
            Journal::open_indexed(state, id, index.as_ref().map(|(seed, _)| seed))?;
        Self::project(
            journal,
            index.filter(|_| reused).map(|(_, projection)| projection),
        )
    }

    pub fn read(journal: Journal) -> io::Result<Self> {
        Self::project(journal, None)
    }

    fn project(journal: Journal, index: Option<(SessionMeta, Recovery, u64)>) -> io::Result<Self> {
        let rebuild = index.is_none();
        let (mut meta, mut recovery, mut after) = match index {
            Some((meta, recovery, seq)) => (Some(meta), recovery, seq),
            None => (None, Recovery::default(), 0),
        };
        while after < journal.watermark() {
            for record in journal.page(after, journal.watermark(), LEGACY_RECORD_BYTES)? {
                if let Event::SessionCreated { cwd, model } = &record.event {
                    if record.seq != 1 {
                        return Err(io::Error::other("unexpected session.created record"));
                    }
                    meta = Some(SessionMeta {
                        id: record.session_id.clone(),
                        name: record.session_id.0.clone(),
                        cwd: cwd.clone(),
                        model: model.clone(),
                        provider: "deepseek".into(),
                        status: Status::Idle,
                        archived: false,
                        created_at: record.at,
                        updated_at: record.at,
                        provenance: None,
                    });
                }
                let meta = meta
                    .as_mut()
                    .ok_or_else(|| io::Error::other("missing session.created record"))?;
                project(meta, &record);
                recovery.apply(&journal, &record)?;
                after = record.seq;
            }
        }
        Ok(Self {
            journal,
            meta: meta.ok_or_else(|| io::Error::other("empty journal"))?,
            recovery,
            rebuild,
        })
    }

    pub fn cursor_token(&self) -> &SessionId {
        &self.recovery.cursor_token
    }

    pub fn record(&mut self, record: &Record) -> io::Result<()> {
        project(&mut self.meta, record);
        self.recovery.apply(&self.journal, record)
    }

    pub fn recover(&mut self, reason: &str, preserve_wait: bool) -> io::Result<()> {
        if let Some(charge) = self.unfinished_charge() {
            let id = self
                .recovery
                .active
                .as_ref()
                .and_then(|turn| turn.id.clone());
            let record = self.journal.append(id, charge)?;
            self.journal.sync()?;
            self.record(&record)?;
        }
        if let Some((turn, waiting)) = self
            .waiting()
            .filter(|(_, waiting)| waiting.resolution == Some(Resolution::Cancelled))
        {
            let id = turn.clone();
            if !waiting.ask_completed {
                let call = &waiting.question.asking.call;
                let record = self.journal.append(
                    Some(id.clone()),
                    Event::ToolCompleted {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        result: Resolution::Cancelled.result(),
                    },
                )?;
                self.record(&record)?;
            }
            let record = self
                .journal
                .append(Some(id), Event::TurnFailed(Terminal::cancelled()))?;
            self.journal.sync()?;
            self.record(&record)?;
            return Ok(());
        }
        if preserve_wait
            && self.recovery.active.as_ref().is_some_and(|turn| {
                turn.waiting.as_ref().is_some_and(|waiting| {
                    waiting.resolution != Some(Resolution::Cancelled)
                        && turn
                            .tools
                            .iter()
                            .all(|id| *id == waiting.question.asking.call.id)
                })
            })
        {
            return Ok(());
        }
        if let Some(turn) = &self.recovery.active {
            let message = if turn.tools.is_empty() {
                format!("Turn interrupted. {reason}")
            } else {
                format!("Turn interrupted. {reason} Paper recorded an unfinished tool with outcome unknown.")
            };
            let record = self.journal.append(
                turn.id.clone(),
                Event::TurnFailed(Terminal {
                    outcome: Outcome::Interrupted,
                    interrupted: true,
                    message: Some(message),
                }),
            )?;
            self.journal.sync()?;
            self.record(&record)?;
        }
        self.meta.status = Status::Idle;
        Ok(())
    }

    pub fn index(&mut self, catalog: &mut Catalog) -> io::Result<()> {
        self.journal.sync()?;
        catalog.index(
            &self.journal,
            &self.meta,
            &serde_json::to_value(&self.recovery)?,
            self.rebuild,
            self.waiting().and_then(|(_, waiting)| {
                if waiting.resolution.is_some() {
                    Some(i64::MIN)
                } else {
                    waiting
                        .question
                        .deadline
                        .map(|time| time.timestamp_micros())
                }
            }),
        )?;
        catalog
            .reconcile_goal(
                &self.meta.id,
                self.goal()
                    .filter(|goal| goal.status == paper_core::work::GoalStatus::Active)
                    .map(|goal| &goal.id),
            )
            .map_err(io::Error::other)?;
        self.rebuild = false;
        Ok(())
    }

    pub fn write_memory(&self) -> io::Result<()> {
        let path = self.journal.directory().join("memory.md");
        match &self.recovery.memory {
            Some(memory) => atomic_write(&path, memory.summary.as_bytes()),
            None if path.exists() => fs::remove_file(path),
            None => Ok(()),
        }
    }

    pub fn history(&self) -> io::Result<History> {
        let mut history = History::default();
        history.memory = self.recovery.memory.clone();
        history.prompt_ratio = self.recovery.prompt_ratio;
        let mut after = history.memory.as_ref().map_or(0, |memory| memory.through);
        while after < self.journal.watermark() {
            for record in self
                .journal
                .page(after, self.journal.watermark(), LEGACY_RECORD_BYTES)?
            {
                history.apply(&record);
                after = record.seq;
            }
        }
        Ok(history)
    }

    pub fn submission(&self, id: &str) -> io::Result<Option<TurnId>> {
        let mut through = self.journal.watermark();
        while through > 0 {
            let mut after = through.saturating_sub(128);
            let first = after;
            while after < through {
                for record in self.journal.page(after, through, LEGACY_RECORD_BYTES)? {
                    if matches!(&record.event, Event::PromptAccepted { submission_id, .. } | Event::InputAccepted { submission_id, .. } if submission_id == id)
                    {
                        return Ok(record.turn_id);
                    }
                    after = record.seq;
                }
            }
            through = first;
        }
        Ok(None)
    }
}

impl Recovery {
    fn apply(&mut self, journal: &Journal, record: &Record) -> io::Result<()> {
        match &record.event {
            Event::UserPrompt { .. }
            | Event::PromptAccepted { .. }
            | Event::InputAccepted { .. } => {
                self.active = Some(OpenTurn {
                    id: record.turn_id.clone(),
                    goal_id: match &record.event {
                        Event::InputAccepted { source, .. } => source.goal_id().cloned(),
                        _ => None,
                    },
                    ..OpenTurn::default()
                });
            }
            Event::TurnStarted {} => {
                self.active.get_or_insert_with(|| OpenTurn {
                    id: record.turn_id.clone(),
                    ..OpenTurn::default()
                });
            }
            Event::TurnCompleted(_) | Event::TurnFailed(_)
                if self
                    .active
                    .as_ref()
                    .is_some_and(|turn| turn.id == record.turn_id) =>
            {
                self.active = None;
            }
            Event::ToolStarted { call_id, name, .. } => {
                if let Some(turn) = self
                    .active
                    .as_mut()
                    .filter(|turn| turn.id == record.turn_id)
                {
                    if let Some(waiting) = &mut turn.waiting {
                        let next = waiting.question.remaining.get(waiting.resumed_tools.len());
                        if let Some(call) =
                            next.filter(|call| call.id == *call_id && call.name == *name)
                        {
                            waiting.resumed_tools.push(RoundTool {
                                start_seq: record.seq,
                                call: call.clone(),
                            });
                        } else {
                            turn.waiting = None;
                        }
                    }
                    turn.tools.insert(call_id.clone());
                }
            }
            Event::ToolCompleted { call_id, .. } => {
                if let Some(turn) = self
                    .active
                    .as_mut()
                    .filter(|turn| turn.id == record.turn_id)
                {
                    turn.tools.remove(call_id);
                    if let Some(waiting) = &mut turn.waiting {
                        if waiting.question.asking.call.id == *call_id {
                            waiting.ask_completed = true;
                        }
                    }
                }
            }
            Event::MonitorChanged(monitor) if monitor.version == 1 => {
                self.monitors.insert(monitor.id.clone(), monitor.clone());
            }
            Event::TodoChanged { version: 1, items } => self.todos.clone_from(items),
            Event::GoalChanged(goal) if goal.version == 1 => self.goal = Some(goal.clone()),
            Event::GoalRequestStarted { goal_id, estimate } => {
                if let Some(turn) = self
                    .active
                    .as_mut()
                    .filter(|turn| turn.id == record.turn_id)
                {
                    turn.request = Some(GoalRequest {
                        seq: record.seq,
                        goal_id: goal_id.clone(),
                        estimate: *estimate,
                        exact: None,
                    });
                }
            }
            Event::Usage(usage) => {
                self.usage.get_or_insert_with(Usage::default).add(usage);
                if let Some(request) = self
                    .active
                    .as_mut()
                    .filter(|turn| turn.id == record.turn_id)
                    .and_then(|turn| turn.request.as_mut())
                {
                    request.exact = Some(usage.total_tokens);
                }
            }
            Event::GoalRequestCharged {
                request_seq,
                goal_id,
                tokens,
                estimated,
            } => {
                if let Some(turn) = self
                    .active
                    .as_mut()
                    .filter(|turn| turn.id == record.turn_id)
                {
                    if turn.request.as_ref().is_some_and(|request| {
                        request.seq == *request_seq && &request.goal_id == goal_id
                    }) {
                        turn.request = None;
                        if let Some(goal) = self.goal.as_mut().filter(|goal| &goal.id == goal_id) {
                            goal.charge(*tokens, *estimated);
                        }
                    }
                }
            }
            Event::QuestionWaiting(question) if question.version == 1 => {
                if let Some(turn) = self
                    .active
                    .as_mut()
                    .filter(|turn| turn.id == record.turn_id)
                {
                    turn.waiting = Some(Waiting {
                        question: question.clone(),
                        resolution: None,
                        ask_completed: false,
                        resumed_tools: Vec::new(),
                        round_committed: false,
                    });
                }
            }
            Event::QuestionResolved { id, resolution } => {
                if let Some(waiting) = self
                    .active
                    .as_mut()
                    .filter(|turn| turn.id == record.turn_id)
                    .and_then(|turn| turn.waiting.as_mut())
                    .filter(|waiting| &waiting.question.id == id)
                {
                    waiting.resolution = Some(resolution.clone());
                }
            }
            Event::RoundCommitted { .. } => {
                if let Some(waiting) = self
                    .active
                    .as_mut()
                    .filter(|turn| turn.id == record.turn_id)
                    .and_then(|turn| turn.waiting.as_mut())
                {
                    waiting.round_committed = true;
                }
            }
            Event::QuestionContinued {} => {
                if let Some(turn) = self
                    .active
                    .as_mut()
                    .filter(|turn| turn.id == record.turn_id)
                {
                    turn.waiting = None;
                }
            }
            Event::ContextCompacted {
                version: 1,
                through_seq,
                summary,
                ..
            } if (1..record.seq).contains(through_seq)
                && self
                    .memory
                    .as_ref()
                    .is_none_or(|memory| memory.through < *through_seq) =>
            {
                let boundary = journal.page(through_seq - 1, *through_seq, LEGACY_RECORD_BYTES)?;
                if boundary.first().is_some_and(|record| {
                    matches!(record.event, Event::TurnCompleted(_) | Event::TurnFailed(_))
                }) {
                    self.memory = Some(Memory {
                        through: *through_seq,
                        summary: summary.clone(),
                    });
                }
            }
            Event::ContextCalibrated { tokens_per_byte }
                if (0.05..=2.0).contains(tokens_per_byte) =>
            {
                self.prompt_ratio = Some(*tokens_per_byte);
            }
            _ => {}
        }
        Ok(())
    }
}

fn project(meta: &mut SessionMeta, record: &Record) {
    meta.updated_at = record.at;
    match &record.event {
        Event::SessionMetadata { name, provider } => {
            meta.name.clone_from(name);
            meta.provider.clone_from(provider);
        }
        Event::SessionArchive { archived } => meta.archived = *archived,
        Event::SessionForked(provenance) => meta.provenance = Some(provenance.clone()),
        Event::SessionStatus { status } => meta.status = *status,
        Event::QuestionWaiting(_) => meta.status = Status::Waiting,
        Event::QuestionResolved { .. } => meta.status = Status::Busy,
        Event::TurnCompleted(_) | Event::TurnFailed(_) => meta.status = Status::Idle,
        _ => {}
    }
}
