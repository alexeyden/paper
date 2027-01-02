use crate::{
    redact::Redactor,
    storage::Stored,
    turn::{Worker, SUMMARY_INSTRUCTIONS},
};
use futures_util::StreamExt;
use paper_core::route::{AuthMode, ProviderId, Route, Selection, TaskClass};
use paper_core::{
    config::ContextLimits,
    event::{Event, Outcome, Record, Status, Terminal},
    ids::{QuestionId, SessionId, TurnId},
    question::{Resolution, WaitingQuestion},
    rpc::{notification, RpcError, MAX_RESPONSE_BYTES},
    schedule::{InputDelivery, InputSource, PendingInput},
    session::Provenance,
};
use paper_providers::{CompletionRequest, Message, Provider, ProviderEvent, StopReason};
use paper_session::{Catalog, Journal, JournalReader, LEGACY_RECORD_BYTES};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::File,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(crate) type SessionRegistry = Mutex<HashMap<SessionId, SessionEntry>>;

pub(crate) enum SessionEntry {
    Running(mpsc::Sender<Command>),
    Failed,
}

const IDLE_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) type Reply = oneshot::Sender<Result<Value, RpcError>>;

pub(crate) struct Subscriber {
    pub id: u64,
    pub events: mpsc::Sender<Value>,
    pub disconnected: CancellationToken,
    pub wake: Option<Arc<Notify>>,
}

pub(crate) enum Command {
    Attach {
        after: u64,
        tail: Option<u64>,
        cursor_token: Option<SessionId>,
        subscriber: Subscriber,
        reply: Reply,
    },
    Detach(u64),
    Page {
        after: u64,
        through: Option<u64>,
        reply: Reply,
    },
    ActivityStart {
        before: u64,
        token: SessionId,
        reply: Reply,
    },
    History {
        after: u64,
        through: u64,
        token: SessionId,
        trailing_images: bool,
        reply: Reply,
    },
    Resume(Reply),
    Submission {
        id: String,
        reply: Reply,
    },
    Close(Reply),
    Delete(Reply),
    Export {
        path: PathBuf,
        include_draft: bool,
        reply: Reply,
    },
    Fork {
        name: Option<String>,
        through: u64,
        state: PathBuf,
        reply: Reply,
    },
    Prompt {
        queue_if_busy: bool,
        text: String,
        submission: Option<String>,
        reply: Reply,
    },
    Input(PendingInput, Reply),
    Suspend {
        id: TurnId,
        question: WaitingQuestion,
        ack: oneshot::Sender<Result<(), ()>>,
    },
    GoalRequest {
        turn: TurnId,
        goal: paper_core::ids::GoalId,
        estimate: u64,
        reply: Reply,
    },
    Answer {
        id: QuestionId,
        answers: Vec<Value>,
        reply: Reply,
    },
    Drain(TurnId, bool, oneshot::Sender<Result<Vec<String>, RpcError>>),
    CheckWaiting(Reply),
    RefreshScheduleCount(Reply),
    MonitorEvent {
        event: Event,
        reply: Reply,
    },
    Operation {
        method: String,
        args: Value,
        start_seq: Option<u64>,
        reply: Reply,
    },
    Cancel {
        id: TurnId,
        reply: Reply,
    },
    Persist {
        id: TurnId,
        event: Event,
        ack: oneshot::Sender<Result<u64, ()>>,
    },
    Compacted {
        cancel: CancellationToken,
        token: SessionId,
        model: String,
        through: u64,
        summary: String,
        usage: Option<paper_core::event::Usage>,
    },
    Finished {
        id: TurnId,
        terminal: Option<Terminal>,
    },
}

#[derive(Clone)]
pub(crate) struct Settings {
    pub providers: HashMap<ProviderId, Arc<dyn Provider>>,
    pub auth: Option<Arc<crate::auth::Auth>>,
    pub provider_configs: Arc<paper_core::config::Providers>,
    pub pricing: Arc<HashMap<String, paper_core::config::ModelPrice>>,
    pub task_routes: HashMap<TaskClass, Selection>,
    pub presets: Arc<std::collections::BTreeMap<String, paper_core::preset::PresetConfig>>,
    pub agents: paper_core::config::AgentsConfig,
    pub child_route: Option<Selection>,
    pub limits: paper_core::config::LimitsConfig,
    pub plan_turns: Arc<tokio::sync::Semaphore>,
    pub web: paper_tools::WebTools,
    pub state_lock: Arc<File>,
    pub max_steps: usize,
    pub context: ContextLimits,
    pub shell_path: Option<OsString>,
    pub skill_paths: crate::workspace::SkillPaths,
    pub project_memory_auto_save: bool,
    pub redactor: Arc<Redactor>,
    pub dispatch: Arc<Notify>,
    pub clock: crate::schedule::Clock,
}

#[derive(Debug)]
pub(crate) struct MissingCredential(pub(crate) String);

impl std::fmt::Display for MissingCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for MissingCredential {}

impl Settings {
    pub(crate) fn preset(
        &self,
        name: &str,
        account: Option<String>,
    ) -> anyhow::Result<paper_core::preset::Preset> {
        let config = self.presets.get(name).ok_or_else(|| {
            anyhow::anyhow!("Unknown preset. Use /preset to list configured presets.")
        })?;
        let preset = config.resolve(
            name,
            account.or_else(|| self.auth.as_ref().and_then(|a| a.active())),
        )?;
        anyhow::ensure!(
            self.redactor.text(name) == name
                && preset
                    .targets()
                    .all(|t| self.redactor.text(&t.selection.model) == t.selection.model),
            "Preset contains credentials"
        );
        Ok(preset)
    }

    pub(crate) fn validate_preset(
        &self,
        preset: &paper_core::preset::Preset,
    ) -> anyhow::Result<()> {
        for target in preset.targets() {
            if target.selection.route.provider == ProviderId::Local {
                self.provider_configs
                    .local
                    .model_id(target.selection.slug())?;
            }
            self.provider(&target.selection.route)?;
        }
        Ok(())
    }

    pub(crate) fn shell_path(&self) -> Option<OsString> {
        self.shell_path
            .as_ref()
            .filter(|path| !self.redactor.contains_secret(path.as_encoded_bytes()))
            .cloned()
    }

    pub(crate) fn select(
        &self,
        base: &Selection,
        provider: Option<&str>,
        model: Option<&str>,
        task_class: Option<TaskClass>,
        auth: Option<AuthMode>,
        account: Option<&str>,
    ) -> anyhow::Result<Selection> {
        let mut selection = if let (None, None, Some(configured)) = (
            provider,
            model,
            task_class.and_then(|class| self.task_routes.get(&class)),
        ) {
            configured.clone()
        } else {
            Selection::resolve(base, provider, model)?
        };
        if selection.route.provider == ProviderId::Openai
            && base.route.provider != ProviderId::Openai
        {
            selection.route.auth = self.provider_configs.openai.auth;
        }
        if let Some(auth) = auth {
            if selection.route.auth != auth {
                selection.route.auth = auth;
                selection.route.account = None;
            }
        }
        if let Some(account) = account {
            anyhow::ensure!(
                selection.route.auth == AuthMode::ChatgptPlan,
                "Account requires ChatGPT plan billing"
            );
            selection.route.account = Some(account.into());
        }
        if selection.route.auth == AuthMode::ChatgptPlan && selection.route.account.is_none() {
            if selection.route.provider == base.route.provider
                && base.route.auth == AuthMode::ChatgptPlan
            {
                selection.route.account.clone_from(&base.route.account);
            }
            if selection.route.account.is_none() {
                selection.route.account = self.auth.as_ref().and_then(|auth| auth.active());
            }
        }
        if selection.route.provider == ProviderId::Local {
            self.provider_configs.local.model_id(selection.slug())?;
        }
        self.provider(&selection.route)?;
        Ok(selection)
    }

    pub(crate) fn provider(&self, route: &Route) -> anyhow::Result<Arc<dyn Provider>> {
        if route.auth == AuthMode::ChatgptPlan {
            anyhow::ensure!(
                route.provider == ProviderId::Openai,
                "ChatGPT plan requires OpenAI"
            );
            let auth = self
                .auth
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("ChatGPT sign-in is unavailable"))?;
            let account = route
                .account
                .as_ref()
                .filter(|id| auth.available(id))
                .ok_or_else(|| {
                    MissingCredential("Sign in to the selected ChatGPT plan account".into())
                })?;
            return Ok(Arc::new(crate::auth::PlanProvider {
                auth: auth.clone(),
                account: account.clone(),
                idle_secs: self.provider_configs.openai.idle_timeout_secs,
            }));
        }
        anyhow::ensure!(
            route.account.is_none(),
            "Account requires ChatGPT plan billing"
        );
        if let Some(key) = self.auth.as_ref().and_then(|auth| auth.key(route.provider)) {
            return match route.provider {
                ProviderId::Deepseek => Ok(Arc::new(paper_providers::DeepSeek::new(
                    &self.provider_configs.deepseek,
                    Some(key),
                )?)),
                ProviderId::Openai => Ok(Arc::new(paper_providers::OpenAi::new(
                    &self.provider_configs.openai,
                    key,
                )?)),
                ProviderId::Local => Ok(Arc::new(paper_providers::Local::new(
                    &self.provider_configs.local,
                    key,
                )?)),
                ProviderId::Kimi => Ok(Arc::new(paper_providers::Kimi::new(
                    &self.provider_configs.kimi,
                    Some(key),
                )?)),
            };
        }
        self.providers.get(&route.provider).cloned().ok_or_else(|| {
            MissingCredential(format!(
                "Missing {} API key in the daemon environment",
                route.provider.name()
            ))
            .into()
        })
    }
}

struct Active {
    id: TurnId,
    cancel: CancellationToken,
}

struct IdleCompaction {
    previous: Option<String>,
    compact: Vec<Message>,
    through: u64,
}

pub(crate) struct Session {
    pub(super) stored: Stored,
    pub(super) owner: Weak<crate::server::State>,
    pub(super) settings: Settings,
    pub(super) catalog: Arc<Mutex<Catalog>>,
    subscribers: Vec<Subscriber>,
    active: Option<Active>,
    compact_at: Option<tokio::time::Instant>,
    idle_compaction: Option<CancellationToken>,
    close: Vec<Reply>,
    failed: bool,
}

impl Session {
    pub(crate) fn create(
        id: SessionId,
        state: &Path,
        cwd: &Path,
        selection: &Selection,
        name: Option<String>,
        policy: Option<paper_core::peer::ChildPolicy>,
        preset: Option<Box<paper_core::preset::Preset>>,
        effort: paper_core::route::Effort,
        settings: Settings,
        catalog: Arc<Mutex<Catalog>>,
    ) -> Result<(), RpcError> {
        let model = &selection.model;
        let cwd = cwd
            .to_str()
            .ok_or_else(|| RpcError::new(-32602, "cwd must be valid UTF-8"))?;
        if settings.redactor.text(cwd) != cwd || settings.redactor.text(model) != *model {
            return Err(RpcError::new(
                -32602,
                "cwd and model must be persistable without credentials",
            ));
        }
        let staging = policy
            .as_ref()
            .map(|_| state.join(format!(".spawn-{}", uuid::Uuid::new_v4().simple())));
        let mut journal = Journal::create(staging.as_deref().unwrap_or(state), id.clone())
            .map_err(storage_error)?;
        let creation = Event::SessionCreated {
            cwd: cwd.into(),
            model: model.clone(),
            route: (selection.route != Route::default()).then(|| selection.route.clone()),
        };
        journal.append(None, creation).map_err(storage_error)?;
        // Keep the legacy two-record creation shape for clients without a name.
        let event = match name {
            Some(name) => Event::SessionMetadata {
                name: settings.redactor.text(&name),
                provider: selection.route.provider.name().into(),
            },
            None => Event::SessionStatus {
                status: Status::Idle,
            },
        };
        journal.append(None, event).map_err(storage_error)?;
        if let Some(preset) = preset {
            let model_changed = preset.main.selection != *selection;
            let effort_changed = preset.main.effort != effort;
            journal
                .append(None, Event::SessionPreset(Some(preset)))
                .map_err(storage_error)?;
            if model_changed {
                journal
                    .append(None, Event::SessionSelection(selection.clone()))
                    .map_err(storage_error)?;
            }
            if effort_changed {
                journal
                    .append(None, Event::SessionEffort(effort))
                    .map_err(storage_error)?;
            }
        }
        if let Some(policy) = policy {
            journal
                .append(None, Event::ChildPolicy(policy))
                .map_err(storage_error)?;
            journal.sync().map_err(storage_error)?;
            let sessions = state.join("sessions");
            std::fs::rename(journal.directory(), sessions.join(&id.0)).map_err(storage_error)?;
            File::open(&sessions)
                .and_then(|f| f.sync_all())
                .map_err(storage_error)?;
            drop(journal);
            let mut stored = Stored::load(state, id, None).map_err(storage_error)?;
            stored
                .index(&mut catalog.lock().expect("catalog"))
                .map_err(storage_error)?;
            if let Some(dir) = staging {
                let _ = std::fs::remove_dir(dir.join("sessions"));
                let _ = std::fs::remove_dir(dir);
            }
            return Ok(());
        }
        let mut stored = Stored::read(journal).map_err(storage_error)?;
        stored
            .index(&mut catalog.lock().expect("catalog"))
            .map_err(storage_error)?;
        Ok(())
    }

    pub(crate) fn new(
        stored: Stored,
        settings: Settings,
        catalog: Arc<Mutex<Catalog>>,
        owner: Weak<crate::server::State>,
    ) -> Self {
        Self {
            stored,
            owner,
            settings,
            catalog,
            subscribers: Vec::new(),
            active: None,
            compact_at: None,
            idle_compaction: None,
            close: Vec::new(),
            failed: false,
        }
    }

    pub(crate) fn spawn(
        mut self,
        tasks: &TaskTracker,
        shutdown: CancellationToken,
        registry: Weak<SessionRegistry>,
    ) -> mpsc::Sender<Command> {
        let (tx, mut rx) = mpsc::channel(64);
        let background = tasks.clone();
        // Weak sender lets the task exit if its owner drops the registry.
        let weak = tx.downgrade();
        tasks.spawn(async move {
            let mut shutting_down = false;
            let idle = tokio::time::sleep(IDLE_TIMEOUT);
            tokio::pin!(idle);
            loop {
                if shutting_down && self.active.is_none() {
                    break;
                }
                tokio::select! {
                    _ = shutdown.cancelled(), if !shutting_down => {
                        shutting_down = true;
                        if let Some(active) = &self.active { active.cancel.cancel(); }
                    }
                    command = rx.recv() => {
                        let Some(command) = command else { break };
                        if let Command::Delete(reply) = command {
                            let Some(registry) = registry.upgrade() else { break };
                            let mut registry = registry.lock().expect("session registry");
                            match self.stage_deletion() {
                                Ok(path) => {
                                    let id = self.stored.meta.id.clone();
                                    let result = self.finish_deletion(&path);
                                    if result.is_ok() {
                                        registry.remove(&id);
                                    } else {
                                        registry.insert(id, SessionEntry::Failed);
                                    }
                                    self.cancel_idle_compaction();
                                    drop(self);
                                    drop(registry);
                                    if result.is_ok() {
                                        background.spawn_blocking(move || crate::server::remove_deleted_session(&path));
                                    }
                                    let _ = reply.send(result.map(|()| json!({"deleted":true})));
                                    return;
                                }
                                Err(error) => { let _ = reply.send(Err(error)); }
                            }
                            continue;
                        }
                        self.handle(command, &weak, shutting_down, &background);
                        idle.as_mut().reset(tokio::time::Instant::now() + IDLE_TIMEOUT);
                    }
                    _ = async {
                        if let Some(at) = self.compact_at {
                            tokio::time::sleep_until(at).await;
                        }
                    }, if self.compact_at.is_some() => {
                        self.compact_at = None;
                        self.start_idle_compaction(&weak, &background);
                    }
                    _ = &mut idle, if self.active.is_none() && self.compact_at.is_none() => {
                        let Some(registry) = registry.upgrade() else { break };
                        let mut registry = registry.lock().expect("session registry");
                        // The registry serializes activation with closing the old writer.
                        // Any RPC, attachment, or worker holding a sender keeps it alive.
                        if weak.strong_count() == 1 && rx.is_empty() {
                            let id = self.stored.meta.id.clone();
                            let failed = self.failed;
                            drop(self);
                            if failed {
                                registry.insert(id, SessionEntry::Failed);
                            } else {
                                registry.remove(&id);
                            }
                            return;
                        }
                        idle.as_mut().reset(tokio::time::Instant::now() + IDLE_TIMEOUT);
                    }
                }
            }
            self.cancel_idle_compaction();
        });
        tx
    }

    fn stage_deletion(&mut self) -> Result<PathBuf, RpcError> {
        if self.active.is_some()
            || self
                .subscribers
                .iter()
                .any(|reader| !reader.disconnected.is_cancelled())
        {
            return Err(RpcError::new(-32002, "Session is open or running. Close its sheets and wait for active work before deleting it."));
        }
        let owner = self
            .owner
            .upgrade()
            .ok_or_else(|| RpcError::new(-32005, "Daemon is stopping"))?;
        let id = &self.stored.meta.id;
        let trash = owner
            .state_dir
            .join(crate::server::DELETED_SESSIONS)
            .join(&id.0);
        std::fs::rename(self.stored.journal.directory(), &trash).map_err(storage_error)?;
        owner.monitors.cancel_session(id);
        Ok(trash)
    }

    fn finish_deletion(&self, trash: &Path) -> Result<(), RpcError> {
        for directory in [self.stored.journal.directory().parent(), trash.parent()] {
            File::open(directory.expect("session parent directory"))
                .and_then(|file| file.sync_all())
                .map_err(storage_error)?;
        }
        self.catalog
            .lock()
            .expect("catalog")
            .delete_session(&self.stored.meta.id)
            .map_err(storage_error)
    }

    fn handle(
        &mut self,
        command: Command,
        sender: &mpsc::WeakSender<Command>,
        shutting_down: bool,
        background: &TaskTracker,
    ) {
        match command {
            Command::Delete(_) => unreachable!("deletion is handled by the actor loop"),
            Command::Attach {
                after,
                tail,
                cursor_token,
                subscriber,
                reply,
            } => {
                let _ = reply.send(self.attach(after, tail, cursor_token, subscriber));
            }
            Command::Detach(id) => self.subscribers.retain(|subscriber| subscriber.id != id),
            Command::Page {
                after,
                through,
                reply,
            } => {
                if self.failed {
                    let _ = reply.send(Err(storage_error("previous write failed")));
                } else {
                    let reader = self.stored.journal.reader();
                    background.spawn_blocking(move || {
                        let _ = reply.send(Self::page(&reader, after, through));
                    });
                }
            }
            Command::ActivityStart {
                before,
                token,
                reply,
            } => {
                if self.failed || &token != self.stored.cursor_token() {
                    let _ = reply.send(Err(RpcError::new(
                        -32006,
                        "Session history changed. Reopen the session.",
                    )));
                } else {
                    let reader = self.stored.journal.reader();
                    background.spawn_blocking(move || {
                        let _ = reply.send(Self::activity_start(&reader, before));
                    });
                }
            }
            Command::History {
                after,
                through,
                token,
                trailing_images,
                reply,
            } => {
                if self.failed || &token != self.stored.cursor_token() {
                    let _ = reply.send(Err(RpcError::new(
                        -32006,
                        "Session history changed. Reopen the session.",
                    )));
                } else {
                    let reader = self.stored.journal.reader();
                    let id = self.stored.meta.id.clone();
                    let catalog = self.catalog.clone();
                    background.spawn_blocking(move || {
                        let result =
                            Self::page(&reader, after, Some(through)).and_then(|mut page| {
                                let end = page["through"].as_u64().expect("history page watermark");
                                let preferences = catalog
                                    .lock()
                                    .expect("catalog")
                                    .preferences_between(&id, after, end)
                                    .map_err(storage_error)?;
                                page["preferences"] = json!(preferences);
                                if trailing_images && end == through {
                                    page["images"] = json!(Self::trailing_artifacts(&reader, end)?);
                                }
                                Ok(page)
                            });
                        let _ = reply.send(result);
                    });
                }
            }
            Command::Submission { id, reply } => {
                let _ = reply.send(self.queued_receipt(&id).and_then(|receipt| {
                    match receipt {
                        Some(receipt) => Ok(receipt),
                        None => self
                            .stored
                            .submission(&id)
                            .map(|turn_id| json!({"turn_id":turn_id}))
                            .map_err(storage_error),
                    }
                }));
            }
            Command::Resume(reply) => {
                let result = if self.close.is_empty() {
                    self.archive(false).map(|()| json!(self.stored.meta))
                } else {
                    Err(RpcError::new(-32002, "Session is closing"))
                };
                let _ = reply.send(result);
            }
            Command::Close(reply) => {
                if let Some(active) = &self.active {
                    self.close.push(reply);
                    active.cancel.cancel();
                } else {
                    let result = self.cancel_waiting().and_then(|_| self.archive(true));
                    let _ = reply.send(result.map(|()| json!(self.stored.meta)));
                }
            }
            Command::Export {
                path,
                include_draft,
                reply,
            } => {
                let reader = self.stored.journal.reader();
                let dir = self.stored.journal.directory().to_owned();
                let meta = self.stored.meta.clone();
                background.spawn_blocking(move || {
                    let result = crate::archive::export(&reader, &dir, &meta, &path, include_draft)
                        .map(|_| json!({"path":path}))
                        .map_err(|e| storage_error(format!("{e:#}")));
                    let _ = reply.send(result);
                });
            }
            Command::Fork {
                name,
                through,
                state,
                reply,
            } => {
                let reader = self.stored.journal.reader();
                let source = self.stored.meta.id.clone();
                let policy = self.stored.meta.policy.clone();
                let catalog = self.catalog.clone();
                background.spawn_blocking(move || {
                    let _ = reply.send(Self::fork(
                        &reader, source, policy, through, name, &state, &catalog,
                    ));
                });
            }
            Command::Prompt {
                queue_if_busy,
                text,
                submission,
                reply,
            } => {
                let result = sender
                    .upgrade()
                    .filter(|_| !shutting_down)
                    .ok_or_else(|| RpcError::new(-32005, "Daemon is stopping"))
                    .and_then(|sender| {
                        self.submit_user_prompt(text, submission, queue_if_busy, sender)
                    });
                let _ = reply.send(result);
            }
            Command::Input(input, reply) => {
                let result = sender
                    .upgrade()
                    .filter(|_| !shutting_down)
                    .ok_or_else(|| RpcError::new(-32005, "Daemon is stopping"))
                    .and_then(|sender| self.deliver(input, sender));
                let _ = reply.send(result);
            }
            Command::Operation {
                method,
                args,
                start_seq,
                reply,
            } => {
                let result = if self.failed || shutting_down {
                    Err(storage_error("Session unavailable"))
                } else {
                    self.operation(&method, args, start_seq)
                };
                let _ = reply.send(result);
            }
            Command::Suspend { id, question, ack } => {
                let result = if !shutting_down
                    && self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.id == id && !active.cancel.is_cancelled())
                    && self.close.is_empty()
                {
                    self.append(Some(id), Event::QuestionWaiting(question))
                        .map(|_| {
                            self.active = None;
                            self.settings.dispatch.notify_one();
                        })
                        .map_err(|_| ())
                } else {
                    Err(())
                };
                let _ = ack.send(result);
            }
            Command::GoalRequest {
                turn,
                goal,
                estimate,
                reply,
            } => {
                let result = if self.matches(&turn) && !shutting_down {
                    match self
                        .stored
                        .goal()
                        .filter(|current| {
                            current.id == goal
                                && current.status == paper_core::work::GoalStatus::Active
                        })
                        .cloned()
                    {
                        Some(current) => self
                            .append(
                                Some(turn),
                                Event::GoalRequestStarted {
                                    goal_id: goal,
                                    estimate,
                                },
                            )
                            .map(|record| json!({"seq":record.seq,"goal":current})),
                        None => Ok(Value::Null),
                    }
                } else {
                    Err(storage_error("Turn unavailable"))
                };
                let _ = reply.send(result);
            }
            Command::Answer { id, answers, reply } => {
                let result = sender
                    .upgrade()
                    .filter(|_| !shutting_down)
                    .ok_or_else(|| RpcError::new(-32005, "Daemon is stopping"))
                    .and_then(|sender| self.answer(&id, answers, sender));
                let _ = reply.send(result);
            }
            Command::MonitorEvent { event, reply } => {
                let wake = matches!(
                    event,
                    Event::MonitorChanged(_) | Event::MonitorFinished { .. }
                );
                let result = match event {
                    Event::MonitorProgress { id, progress } => {
                        self.monitor_progress(id, progress).map(|_| json!(null))
                    }
                    _ => self.append(None, event).map(|_| json!(null)),
                };
                if wake && result.is_ok() {
                    self.settings.dispatch.notify_one();
                }
                let _ = reply.send(result);
            }
            Command::Drain(turn, incorporate, reply) => {
                let cancelled = self
                    .active
                    .as_ref()
                    .is_some_and(|active| active.cancel.is_cancelled());
                let result = if cancelled || shutting_down {
                    Ok(Vec::new())
                } else {
                    self.drain_messages(&turn, incorporate)
                };
                let _ = reply.send(result);
            }
            Command::RefreshScheduleCount(reply) => {
                let _ = reply.send(self.refresh_schedule_count().map(|()| json!(null)));
            }
            Command::CheckWaiting(reply) => {
                let result = sender
                    .upgrade()
                    .filter(|_| !shutting_down)
                    .ok_or_else(|| RpcError::new(-32005, "Daemon is stopping"))
                    .and_then(|sender| self.check_waiting(sender));
                let _ = reply.send(result.map(|()| json!(null)));
            }
            Command::Cancel { id, reply } => {
                let cancelled = self.matches(&id);
                if let Some(active) = self.active.as_ref().filter(|_| cancelled) {
                    active.cancel.cancel();
                }
                let result =
                    if !cancelled && self.stored.waiting().is_some_and(|(turn, _)| *turn == id) {
                        self.cancel_waiting().map(|()| json!({"cancelled":true}))
                    } else {
                        Ok(json!({"cancelled":cancelled}))
                    };
                let _ = reply.send(result);
            }
            Command::Persist { id, event, ack } => {
                let result = if self.matches(&id) {
                    if let Event::ToolStarted {
                        name, arguments, ..
                    } = &event
                    {
                        if name.starts_with("fs.")
                            && self
                                .stored
                                .meta
                                .policy
                                .as_ref()
                                .is_none_or(|p| p.tools.contains(name))
                        {
                            let write = matches!(name.as_str(), "fs.write" | "fs.edit");
                            let path = arguments["path"].as_str().or_else(|| {
                                matches!(name.as_str(), "fs.grep" | "fs.glob" | "fs.list")
                                    .then_some(".")
                            });
                            if let Some(path) = path.filter(|p| !p.is_empty()) {
                                if let Err(error) =
                                    self.path_action(path, write.then_some("file"), "write")
                                {
                                    eprintln!("paperd: advisory claim check: {}", error.message);
                                }
                            }
                        }
                    }
                    self.append(Some(id), event)
                        .map(|record| record.seq)
                        .map_err(|_| ())
                } else {
                    Err(())
                };
                let _ = ack.send(result);
            }
            Command::Compacted {
                cancel,
                token,
                model,
                through,
                summary,
                usage,
            } => {
                if cancel.is_cancelled() {
                    return;
                }
                self.idle_compaction = None;
                if self.active.is_none()
                    && !self.failed
                    && &token == self.stored.cursor_token()
                    && model == self.stored.meta.model
                {
                    if let Some(usage) = usage {
                        let _ = self.append(None, Event::Usage(usage));
                    }
                    let _ = self.append(
                        None,
                        Event::ContextCompacted {
                            version: 1,
                            model,
                            through_seq: through,
                            summary,
                        },
                    );
                }
            }
            Command::Finished { id, terminal } if self.matches(&id) => {
                let interrupted = self
                    .active
                    .take()
                    .is_some_and(|active| active.cancel.is_cancelled());
                if let Some(charge) = self.stored.unfinished_charge() {
                    let _ = self.append(Some(id.clone()), charge);
                }
                if let Some(mut terminal) = terminal {
                    if interrupted && terminal.outcome != Outcome::Cancelled {
                        terminal = Terminal::cancelled();
                    }
                    let terminal = if terminal.outcome == Outcome::Success {
                        Event::TurnCompleted(terminal)
                    } else {
                        Event::TurnFailed(terminal)
                    };
                    if self
                        .append(
                            Some(id.clone()),
                            Event::SessionStatus {
                                status: Status::Idle,
                            },
                        )
                        .is_ok()
                    {
                        let _ = self.append(Some(id), terminal);
                    }
                }
                self.settings.dispatch.notify_one();
                if !shutting_down && self.close.is_empty() {
                    self.schedule_idle_compaction();
                }
                if !self.close.is_empty() {
                    let result = self.archive(true);
                    for reply in self.close.drain(..) {
                        let _ = reply.send(result.clone().map(|()| json!(self.stored.meta)));
                    }
                }
            }
            Command::Finished { .. } => {}
        }
    }

    pub(super) fn active_id(&self) -> Option<&TurnId> {
        self.active.as_ref().map(|active| &active.id)
    }

    fn matches(&self, id: &TurnId) -> bool {
        self.active.as_ref().is_some_and(|active| &active.id == id)
    }

    fn cancel_idle_compaction(&mut self) {
        self.compact_at = None;
        if let Some(cancel) = self.idle_compaction.take() {
            cancel.cancel();
        }
    }

    // Only keep eligible session writers alive past IDLE_TIMEOUT. Leave the
    // exchanges on disk during the wait, and ignore attachment/status traffic.
    fn schedule_idle_compaction(&mut self) {
        let limits = &self.settings.context;
        if self.failed
            || self.stored.meta.archived
            || !limits.idle_compaction
            || limits.window(&self.stored.meta.model) < limits.idle_compaction_min_tokens
        {
            return;
        }
        // Stored::history replays only records after the last summary.
        let Ok(history) = self.stored.history() else {
            return;
        };
        if history.exchanges.len() < 2 {
            return;
        }
        let ratio = history.prompt_ratio.unwrap_or(0.25).clamp(0.05, 2.0);
        let fixed = serde_json::to_vec(&paper_tools::definitions()).map_or(0, |tools| tools.len())
            + 8 * 1024;
        let memory = history
            .memory
            .as_ref()
            .map_or(0, |memory| memory.summary.len());
        let exchanges: usize = history
            .exchanges
            .iter()
            .filter_map(|(_, messages)| serde_json::to_vec(messages).ok())
            .map(|encoded| encoded.len())
            .sum();
        let tokens = ((fixed + memory + exchanges) as f64 * ratio).ceil() as usize;
        if tokens >= limits.idle_compaction_min_tokens {
            self.compact_at = Some(
                tokio::time::Instant::now()
                    + Duration::from_secs(u64::from(limits.idle_compaction_delay_secs)),
            );
        }
    }

    fn start_idle_compaction(
        &mut self,
        sender: &mpsc::WeakSender<Command>,
        background: &TaskTracker,
    ) {
        if self.failed
            || self.stored.meta.archived
            || self.active.is_some()
            || self.idle_compaction.is_some()
            || !self.settings.context.idle_compaction
        {
            return;
        }
        let window = self.settings.context.window(&self.stored.meta.model);
        let max_tokens = (window / 4).clamp(32, 4096);
        let Some(candidate) = self.idle_compaction_candidate(window.saturating_sub(max_tokens))
        else {
            return;
        };
        let Some(sender) = sender.upgrade() else {
            return;
        };
        let route = self.stored.meta.route.clone();
        let Ok(provider) = self.settings.provider(&route) else {
            return;
        };
        let model = self.stored.meta.model.clone();
        let effort = self.stored.meta.effort.explicit();
        let token = self.stored.cursor_token().clone();
        let selection = self.stored.meta.selection();
        let price = (route.auth == AuthMode::ApiKey)
            .then(|| self.settings.pricing.get(&model))
            .flatten()
            .cloned();
        let redactor = self.settings.redactor.clone();
        let cancel = CancellationToken::new();
        self.idle_compaction = Some(cancel.clone());
        background.spawn(async move {
            let fallback = crate::history::fallback_summary(&candidate.compact);
            let mut history = Vec::new();
            if let Some(previous) = candidate.previous {
                history.push(Message::User(format!("Earlier summary:\n{previous}")));
            }
            let Ok(encoded) = serde_json::to_string(&candidate.compact) else {
                return;
            };
            history.push(Message::User(encoded));
            let request = CompletionRequest {
                instructions: SUMMARY_INSTRUCTIONS.into(),
                history,
                tools: Vec::new(),
                model: model.clone(),
                effort,
                cache_key: None,
            };
            let mut stream = match tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                stream = provider.stream(request, cancel.clone()) => stream,
            } {
                Ok(stream) => stream,
                Err(_) => return,
            };
            let mut summary = crate::history::SummaryBuffer::new(max_tokens);
            let mut usage = None;
            loop {
                let event = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    event = stream.next() => event,
                };
                match event {
                    Some(Ok(ProviderEvent::TextDelta(text))) => {
                        summary.push(&text);
                    }
                    Some(Ok(ProviderEvent::Done(StopReason::Stop))) => {
                        if summary.is_blank() {
                            return;
                        }
                        break;
                    }
                    Some(Ok(ProviderEvent::Usage(reported))) => usage = Some(reported),
                    Some(Ok(_)) => {}
                    _ => return,
                }
            }
            let summary = redactor.text(&summary.finish(fallback));
            let mut usage = usage;
            if let Some(usage) = &mut usage {
                usage.selection = Some(selection);
                usage.cost_estimate = price.as_ref().map(|price| price.estimate(usage));
            }
            let _ = sender
                .send(Command::Compacted {
                    cancel,
                    token,
                    model,
                    through: candidate.through,
                    summary,
                    usage,
                })
                .await;
        });
    }

    fn idle_compaction_candidate(&self, input_budget: usize) -> Option<IdleCompaction> {
        let history = self.stored.history().ok()?;
        // Keep the newest committed chunk verbatim.
        let (_, older) = history.exchanges.split_last()?;
        let ratio = history.prompt_ratio.unwrap_or(0.25).clamp(0.05, 2.0);
        let mut bytes = SUMMARY_INSTRUCTIONS.len()
            + history
                .memory
                .as_ref()
                .map_or(0, |memory| memory.summary.len());
        let mut compact = Vec::new();
        let mut through = None;
        for (seq, messages) in older {
            let encoded = serde_json::to_vec(messages).ok()?;
            if ((bytes + encoded.len()) as f64 * ratio).ceil() as usize > input_budget {
                break;
            }
            bytes += encoded.len();
            compact.extend(messages.iter().cloned());
            through = Some(*seq);
        }
        Some(IdleCompaction {
            previous: history.memory.map(|memory| memory.summary),
            compact,
            through: through?,
        })
    }

    fn attach(
        &mut self,
        after: u64,
        tail: Option<u64>,
        cursor_token: Option<SessionId>,
        subscriber: Subscriber,
    ) -> Result<Value, RpcError> {
        if self.failed {
            return Err(storage_error("previous write failed"));
        }
        let watermark = self.stored.journal.watermark();
        let reset = after > 0
            && (cursor_token
                .as_ref()
                .is_some_and(|token| token != self.stored.cursor_token())
                || tail.is_some_and(|count| {
                    count > 0 && watermark.saturating_sub(after) > count.saturating_mul(2)
                }));
        let after = if reset || after == 0 {
            tail.map_or(0, |count| watermark.saturating_sub(count))
        } else {
            after
        };
        if after > watermark {
            return Err(RpcError::new(
                -32602,
                "Requested sequence exceeds session watermark",
            ));
        }
        let paged = subscriber.wake.is_some();
        let events = if paged {
            Vec::new()
        } else {
            let events = self
                .stored
                .journal
                .page(after, watermark, LEGACY_RECORD_BYTES)
                .map_err(storage_error)?;
            if events.last().map_or(after, |record| record.seq) != watermark {
                return Err(RpcError::new(
                    -32006,
                    "Use paged attach for this session history",
                ));
            }
            events.into_iter().map(public_record).collect()
        };
        let preferences = if paged {
            let catalog = self.catalog.lock().expect("catalog");
            if let Some(tail) = tail {
                catalog.preferences_between(
                    &self.stored.meta.id,
                    watermark.saturating_sub(tail.saturating_mul(2)),
                    watermark,
                )
            } else {
                catalog.preferences(&self.stored.meta.id)
            }
            .map_err(storage_error)?
        } else {
            Default::default()
        };
        let result = json!({
            "session_id":self.stored.meta.id, "watermark":watermark, "after":after,
            "cursor_token": self.stored.cursor_token(), "reset": reset,
            "active_turn_id": self.active.as_ref().map(|active| &active.id).or_else(|| self.stored.waiting().map(|(turn, _)| turn)),
            "question": self.stored.waiting().map(|(_, waiting)| &waiting.question),
            "tasks": if paged { self.stored.tasks() } else { Vec::new() },
            "schedule_count": self.schedule_count()?,
            "metadata": self.stored.meta, "preferences": preferences,
            "status": self.stored.meta.status,
            "events":events
        });
        if serde_json::to_vec(&result).map_err(storage_error)?.len() > MAX_RESPONSE_BYTES - 1024 {
            return Err(RpcError::new(
                -32006,
                "Session snapshot exceeds frame limit",
            ));
        }
        self.subscribers
            .retain(|existing| existing.id != subscriber.id && !existing.events.is_closed());
        self.subscribers.push(subscriber);
        Ok(result)
    }

    fn deliver(
        &mut self,
        input: PendingInput,
        sender: mpsc::Sender<Command>,
    ) -> Result<Value, RpcError> {
        if !self
            .catalog
            .lock()
            .expect("catalog")
            .input_queued(&input)
            .map_err(storage_error)?
        {
            return Ok(json!({"state":"settled"}));
        }
        let accepted = self.stored.submission(&input.id.0).map_err(storage_error)?;
        let turn = match accepted {
            Some(turn) => Some(turn),
            None if input.source.display_only()
                || self.stored.meta.archived
                || input.source.goal_id().is_some_and(|goal_id| {
                    !self.stored.goal().is_some_and(|goal| {
                        &goal.id == goal_id && goal.status == paper_core::work::GoalStatus::Active
                    })
                }) =>
            {
                if matches!(input.source, InputSource::Message { .. }) && !self.stored.meta.archived
                {
                    self.display_message(&input, None)?;
                }
                None
            }
            None => {
                if self.active.is_some() || self.stored.waiting().is_some() {
                    return Err(RpcError::new(-32002, "Session is busy"));
                }
                let receipt_turn = match &input.source {
                    InputSource::Message { id, .. } => Some(TurnId(format!("turn_{}", id.0))),
                    _ => None,
                };
                let text = self.display_message(&input, receipt_turn)?;
                let source = match &input.source {
                    InputSource::User { .. } => None,
                    source => Some(source.clone()),
                };
                let result = self.prompt(text, Some(input.id.0.clone()), source, sender)?;
                Some(serde_json::from_value(result["turn_id"].clone()).map_err(storage_error)?)
            }
        };
        self.catalog
            .lock()
            .expect("catalog")
            .acknowledge_input(&input, turn.as_ref())
            .map_err(storage_error)?;
        Ok(json!({"state": if turn.is_some() { "accepted" } else { "settled" }, "turn_id":turn}))
    }

    fn operation(
        &mut self,
        method: &str,
        mut args: Value,
        start_seq: Option<u64>,
    ) -> Result<Value, RpcError> {
        if method == "schedule.list" {
            return self
                .catalog
                .lock()
                .expect("catalog")
                .schedule_listing(&self.stored.meta.id)
                .map(|listing| json!(listing))
                .map_err(storage_error);
        }
        self.settings.redactor.value(&mut args);
        match method {
            name if name.starts_with("agent.") => self.peer_operation(method, args, start_seq),
            "shell.monitor" => self.monitor_operation(args, start_seq),
            "schedule.create" | "schedule.delete" => {
                self.schedule_operation(method, args, start_seq)
            }
            _ => self.work_operation(method, args, start_seq),
        }
    }

    fn queue_id(&self, submission: &str) -> paper_core::ids::InputId {
        use base64::Engine;
        let key = format!("{}\0{submission}", self.stored.meta.id.0);
        let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
        paper_core::ids::InputId(format!(
            "input_user_{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
        ))
    }

    fn queued_receipt(&self, submission: &str) -> Result<Option<Value>, RpcError> {
        let delivery = self
            .catalog
            .lock()
            .expect("catalog")
            .input_delivery(&self.stored.meta.id, &self.queue_id(submission))
            .map_err(storage_error)?;
        Ok(delivery.map(|receipt| match receipt {
            InputDelivery::Queued => json!({"queued":true}),
            InputDelivery::Accepted { turn_id } => json!({"turn_id":turn_id}),
            InputDelivery::Settled => json!({"settled":true}),
        }))
    }

    fn submit_user_prompt(
        &mut self,
        text: String,
        submission: Option<String>,
        queue_if_busy: bool,
        sender: mpsc::Sender<Command>,
    ) -> Result<Value, RpcError> {
        if queue_if_busy {
            let key = submission
                .as_deref()
                .ok_or_else(|| RpcError::new(-32602, "Queueing requires a submission ID"))?;
            if let Some(receipt) = self.queued_receipt(key)? {
                return Ok(receipt);
            }
            if self.active.is_some()
                || self.stored.waiting().is_some()
                || self
                    .catalog
                    .lock()
                    .expect("catalog")
                    .queued_head(&self.stored.meta.id)
                    .map_err(storage_error)?
                    .is_some()
            {
                if let Some(turn) = self.stored.submission(key).map_err(storage_error)? {
                    return Ok(json!({"turn_id":turn}));
                }
                if self.stored.meta.archived || !self.close.is_empty() || self.failed {
                    return Err(RpcError::new(
                        -32009,
                        "Session unavailable for queued messages",
                    ));
                }
                if text.trim().is_empty() {
                    return Err(RpcError::new(-32602, "Prompt must not be empty"));
                }
                let input = PendingInput {
                    version: 1,
                    id: self.queue_id(key),
                    session_id: self.stored.meta.id.clone(),
                    text: self.settings.redactor.text(&text),
                    source: InputSource::User {
                        intended_at: (self.settings.clock)(),
                    },
                };
                self.catalog
                    .lock()
                    .expect("catalog")
                    .enqueue_input(&input)
                    .map_err(storage_error)?;
                self.settings.dispatch.notify_one();
                return Ok(json!({"queued":true}));
            }
        }
        self.prompt(text, submission, None, sender)
    }

    fn prompt(
        &mut self,
        text: String,
        submission: Option<String>,
        source: Option<InputSource>,
        sender: mpsc::Sender<Command>,
    ) -> Result<Value, RpcError> {
        if let Some(submission) = &submission {
            if let Some(turn) = self.stored.submission(submission).map_err(storage_error)? {
                return Ok(json!({"turn_id":turn}));
            }
        }
        if self.stored.meta.archived || !self.close.is_empty() {
            return Err(RpcError::new(
                -32009,
                "Session is archived or closing; resume it first",
            ));
        }
        if self.failed {
            return Err(storage_error("previous write failed"));
        }
        if self.active.is_some() || self.stored.waiting().is_some() {
            let turn = self
                .active
                .as_ref()
                .map(|active| &active.id)
                .or_else(|| self.stored.waiting().map(|(id, _)| id));
            return Err(RpcError::new(-32002, "Session is busy").with_data(json!({"turn_id":turn})));
        }
        if text.trim().is_empty() {
            return Err(RpcError::new(-32602, "Prompt must not be empty"));
        }
        let history = self.stored.history().map_err(storage_error)?;
        let id = if submission
            .as_ref()
            .is_some_and(|s| s == &format!("input_task_{}", self.stored.meta.id.0))
        {
            TurnId(format!("turn_task_{}", self.stored.meta.id.0))
        } else if let Some(InputSource::Message { id, .. }) = &source {
            TurnId(format!("turn_{}", id.0))
        } else {
            TurnId::fresh()
        };
        let text = self.settings.redactor.text(&text);
        let current = vec![paper_providers::Message::User(text.clone())];
        let attachments = if matches!(source, None | Some(InputSource::User { .. })) {
            crate::vision::paths(&text)
        } else {
            Vec::new()
        };
        let goal = source.as_ref().and_then(|source| source.goal_id().cloned());
        let user_prompt = source.is_none();
        let accepted = match (submission, source) {
            (Some(submission_id), Some(source)) => Event::InputAccepted {
                submission_id,
                text,
                source,
            },
            (Some(submission_id), None) => Event::PromptAccepted {
                submission_id,
                text,
            },
            _ => Event::UserPrompt { text },
        };
        self.append(Some(id.clone()), accepted)?;
        if user_prompt {
            self.catalog
                .lock()
                .expect("catalog")
                .reset_exchanges(&self.stored.meta.id)
                .map_err(storage_error)?;
        }

        self.append(Some(id.clone()), Event::TurnStarted {})?;
        self.append(
            Some(id.clone()),
            Event::SessionStatus {
                status: Status::Busy,
            },
        )?;
        let mut worker = self.worker(id.clone(), goal, sender);
        worker.attachments = attachments;
        tokio::spawn(worker.run(
            history.exchanges,
            history.memory,
            current,
            history.prompt_ratio,
            None,
        ));
        Ok(json!({"turn_id":id}))
    }

    fn worker(
        &mut self,
        id: TurnId,
        goal: Option<paper_core::ids::GoalId>,
        sender: mpsc::Sender<Command>,
    ) -> Worker {
        self.cancel_idle_compaction();
        let cancel = CancellationToken::new();
        self.active = Some(Active {
            id: id.clone(),
            cancel: cancel.clone(),
        });
        Worker {
            attachments: Vec::new(),
            allowed: self.stored.meta.policy.as_ref().map(|p| p.tools.clone()),
            goal,
            token_budget: self
                .stored
                .meta
                .policy
                .as_ref()
                .and_then(|policy| policy.token_budget),
            prior_tokens: self.stored.usage().child_budget_tokens(),
            spawn_guidance: self.stored.meta.preset.as_ref().map(|p| p.guidance()),
            cache_key: self.stored.meta.id.0.clone(),
            limits: self.settings.limits.clone(),
            plan_turns: self.settings.plan_turns.clone(),
            resume_pending: std::sync::atomic::AtomicBool::new(self.stored.waiting().is_some()),
            id: id.clone(),
            cwd: self.stored.meta.cwd.clone().into(),
            session_dir: self.stored.journal.directory().to_owned(),
            model: self.stored.meta.model.clone(),
            selection: self.stored.meta.selection(),
            effort: self.stored.meta.effort.explicit(),
            price: (self.stored.meta.route.auth == AuthMode::ApiKey)
                .then(|| self.settings.pricing.get(&self.stored.meta.model))
                .flatten()
                .cloned(),
            max_steps: self.settings.max_steps,
            context_window: self.settings.context.window(&self.stored.meta.model),
            compaction_threshold: self.settings.context.compaction_threshold,
            shell_path: self.settings.shell_path(),
            skill_paths: self.settings.skill_paths.clone(),
            project_memory_auto_save: self.settings.project_memory_auto_save,
            catalog: self.catalog.clone(),
            provider: self.settings.provider(&self.stored.meta.route),
            web: self.settings.web.clone(),
            redactor: self.settings.redactor.clone(),
            cancel,
            session: sender,
        }
    }

    fn answer(
        &mut self,
        id: &QuestionId,
        answers: Vec<Value>,
        sender: mpsc::Sender<Command>,
    ) -> Result<Value, RpcError> {
        let mut redacted = Value::Array(answers.clone());
        self.settings.redactor.value(&mut redacted);
        let canonical = redacted.as_array_mut().expect("array");
        for answer in canonical.iter_mut() {
            if let Some(choices) = answer.as_array_mut() {
                choices.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
            }
        }
        let proposed = Resolution::Answered {
            answers: redacted.as_array().expect("array").clone(),
        };
        if let Some(known) = self.stored.resolution(id).map_err(storage_error)? {
            return if known == proposed {
                Ok(json!({"question_id":id,"resolution":known}))
            } else {
                Err(RpcError::new(-32010, "Question already resolved").with_data(json!(known)))
            };
        }
        let (turn, waiting) = self
            .stored
            .waiting()
            .ok_or_else(|| RpcError::new(-32011, "No pending question"))?;
        if &waiting.question.id != id {
            return Err(RpcError::new(-32011, "No pending question with that ID"));
        }
        waiting
            .question
            .validate(&answers)
            .map_err(crate::schedule::invalid)?;
        if waiting
            .question
            .deadline
            .is_some_and(|at| at <= (self.settings.clock)())
        {
            self.check_waiting(sender)?;
            return Err(
                RpcError::new(-32010, "Question timed out").with_data(json!(Resolution::TimedOut))
            );
        }
        self.append(
            Some(turn.clone()),
            Event::QuestionResolved {
                id: id.clone(),
                resolution: proposed.clone(),
            },
        )?;
        self.catalog
            .lock()
            .expect("catalog")
            .reset_exchanges(&self.stored.meta.id)
            .map_err(storage_error)?;
        self.check_waiting(sender)?;
        Ok(json!({"question_id":id,"resolution":proposed}))
    }

    fn check_waiting(&mut self, sender: mpsc::Sender<Command>) -> Result<(), RpcError> {
        if self.active.is_some() || self.failed || self.stored.meta.archived {
            return Ok(());
        }
        let Some((turn, waiting)) = self.stored.waiting() else {
            return Ok(());
        };
        let turn = turn.clone();
        let mut waiting = waiting.clone();
        if waiting.resolution.is_none() {
            if !waiting
                .question
                .deadline
                .is_some_and(|at| at <= (self.settings.clock)())
            {
                return Ok(());
            }
            self.append(
                Some(turn.clone()),
                Event::QuestionResolved {
                    id: waiting.question.id.clone(),
                    resolution: Resolution::TimedOut,
                },
            )?;
            waiting.resolution = Some(Resolution::TimedOut);
        }
        let mut tools = Vec::new();
        if !waiting.round_committed {
            tools.clone_from(&waiting.question.completed);
            if waiting.ask_completed {
                tools.push(waiting.question.asking.clone());
            }
            tools.extend(waiting.resumed_tools.iter().cloned());
        }
        let mut history = self.stored.history().map_err(storage_error)?;
        let continuation = history.continuation(&tools).map_err(storage_error)?;
        let worker = self.worker(turn, self.stored.turn_goal().cloned(), sender);
        tokio::spawn(worker.run(
            history.exchanges,
            history.memory,
            Vec::new(),
            history.prompt_ratio,
            Some((waiting, continuation)),
        ));
        Ok(())
    }

    fn cancel_waiting(&mut self) -> Result<(), RpcError> {
        if let Some((turn, waiting)) = self.stored.waiting() {
            let turn = turn.clone();
            let waiting = waiting.clone();
            if waiting.resolution.is_none() {
                self.append(
                    Some(turn.clone()),
                    Event::QuestionResolved {
                        id: waiting.question.id,
                        resolution: Resolution::Cancelled,
                    },
                )?;
                self.append(
                    Some(turn.clone()),
                    Event::ToolCompleted {
                        call_id: waiting.question.asking.call.id,
                        name: waiting.question.asking.call.name,
                        result: Resolution::Cancelled.result(),
                    },
                )?;
            }
            self.append(Some(turn), Event::TurnFailed(Terminal::cancelled()))?;
        }
        Ok(())
    }

    pub(super) fn append(&mut self, id: Option<TurnId>, event: Event) -> Result<Record, RpcError> {
        if self.failed {
            return Err(storage_error("previous write failed"));
        }
        if matches!(
            event,
            Event::SessionSelection(_)
                | Event::SessionPreset(_)
                | Event::SessionArchive { archived: true }
        ) {
            self.cancel_idle_compaction();
        }
        let barrier = matches!(
            event,
            Event::PeerReceived(_)
                | Event::PeerIncorporated { .. }
                | Event::ClaimWarning { .. }
                | Event::UserPrompt { .. }
                | Event::PromptAccepted { .. }
                | Event::InputAccepted { .. }
                | Event::MonitorChanged(_)
                | Event::MonitorFinished { .. }
                | Event::MonitorOutput { .. }
                | Event::ScheduleChanged { .. }
                | Event::TodoChanged { .. }
                | Event::GoalChanged(_)
                | Event::GoalRequestStarted { .. }
                | Event::GoalRequestCharged { .. }
                | Event::QuestionWaiting(_)
                | Event::QuestionResolved { .. }
                | Event::QuestionContinued {}
                | Event::ToolStarted { .. }
                | Event::ToolCompleted { .. }
                | Event::ImageArtifact { .. }
                | Event::RoundCommitted { .. }
                | Event::TurnCompleted(_)
                | Event::TurnFailed(_)
                | Event::SessionSelection(_)
                | Event::SessionPreset(_)
                | Event::SessionEffort(_)
                | Event::SessionMetadata { .. }
                | Event::SessionArchive { .. }
                | Event::SessionStatus {
                    status: Status::Busy
                }
                | Event::ContextCompacted { .. }
        );
        let index = matches!(
            event,
            Event::PeerReceived(_)
                | Event::PeerIncorporated { .. }
                | Event::ToolStarted { .. }
                | Event::ToolCompleted { .. }
                | Event::TurnCompleted(_)
                | Event::MonitorChanged(_)
                | Event::MonitorFinished { .. }
                | Event::GoalChanged(_)
                | Event::GoalRequestCharged { .. }
                | Event::QuestionWaiting(_)
                | Event::QuestionResolved { .. }
                | Event::QuestionContinued {}
                | Event::TurnFailed(_)
                | Event::SessionSelection(_)
                | Event::SessionPreset(_)
                | Event::SessionEffort(_)
                | Event::SessionMetadata { .. }
                | Event::SessionArchive { .. }
                | Event::SessionStatus {
                    status: Status::Busy
                }
                | Event::ContextCompacted { .. }
        );
        let schedules = matches!(event, Event::ScheduleChanged { .. } | Event::GoalChanged(_));
        let memory = matches!(event, Event::ContextCompacted { .. });
        let result = (|| {
            let record =
                self.stored
                    .journal
                    .append_at(id.clone(), event, (self.settings.clock)())?;
            if barrier {
                self.stored.journal.sync()?;
            }
            self.stored.record(&record)?;
            if memory {
                self.stored.write_memory()?;
            }
            if index {
                let mut catalog = self.catalog.lock().expect("catalog");
                self.stored.index(&mut catalog)?;
                if matches!(record.event, Event::TurnCompleted(_)) {
                    if let Some(owner) = self.owner.upgrade() {
                        let selection = serde_json::to_vec(&self.stored.meta.selection())?;
                        if let Err(error) = paper_session::atomic_write(
                            &owner.state_dir.join("last-model.json"),
                            &selection,
                        ) {
                            eprintln!("paperd: could not remember model selection: {error}");
                        }
                    }
                }
            }
            Ok::<_, std::io::Error>(record)
        })();
        match result {
            Ok(record) => {
                self.publish(notification(
                    "session.event",
                    json!(public_record(record.clone())),
                ));
                if schedules {
                    self.refresh_schedule_count()?;
                }
                Ok(record)
            }
            Err(error) => {
                self.failed = true;
                let error = storage_error(error);
                self.publish(notification(
                    "session.error",
                    json!({"session_id":self.stored.meta.id,"turn_id":id,"error":error}),
                ));
                Err(error)
            }
        }
    }

    fn activity_start(reader: &JournalReader, before: u64) -> Result<Value, RpcError> {
        let mut through = before.min(reader.watermark());
        let mut found_activity = false;
        while through > 0 {
            let after = through.saturating_sub(paper_core::rpc::HISTORY_WINDOW);
            let records = reader
                .page(after, through, LEGACY_RECORD_BYTES)
                .map_err(storage_error)?;
            let Some(first) = records.first() else {
                break;
            };
            for record in records.iter().rev() {
                if !found_activity
                    && matches!(
                        record.event,
                        Event::ReasoningDelta { .. }
                            | Event::ToolStarted { .. }
                            | Event::ToolCompleted { .. }
                    )
                {
                    found_activity = true;
                    continue;
                }
                if found_activity
                    && matches!(
                        record.event,
                        Event::TextDelta { .. }
                            | Event::TurnStarted {}
                            | Event::UserPrompt { .. }
                            | Event::PeerReceived(_)
                    )
                {
                    return Ok(json!({"start": record.seq}));
                }
            }
            through = first.seq.saturating_sub(1);
        }
        Ok(json!({"start": if found_activity {
            0
        } else {
            before.saturating_sub(paper_core::rpc::HISTORY_WINDOW)
        }}))
    }

    fn page(reader: &JournalReader, after: u64, through: Option<u64>) -> Result<Value, RpcError> {
        let watermark = through.unwrap_or_else(|| reader.watermark());
        let events = reader
            .page(after, watermark, 256 * 1024)
            .or_else(|error| {
                if error.kind() == std::io::ErrorKind::InvalidInput {
                    reader.page(
                        after,
                        after.saturating_add(1).min(watermark),
                        LEGACY_RECORD_BYTES,
                    )
                } else {
                    Err(error)
                }
            })
            .map_err(storage_error)?;
        let through = events.last().map_or(after, |record| record.seq);
        Ok(
            json!({"events": events.into_iter().map(public_record).collect::<Vec<_>>(), "through": through}),
        )
    }

    // A window can stop within a text round, before its image references.
    fn trailing_artifacts(
        reader: &JournalReader,
        through: u64,
    ) -> Result<Vec<(u64, String, String)>, RpcError> {
        let mut after = through;
        let mut images = Vec::new();
        while after < reader.watermark() {
            let records = reader
                .page(after, reader.watermark(), LEGACY_RECORD_BYTES)
                .map_err(storage_error)?;
            for record in records {
                after = record.seq;
                match record.event {
                    Event::ImageArtifact {
                        first_text_seq,
                        source,
                        path,
                    } if first_text_seq <= through => {
                        images.push((first_text_seq, source, path));
                    }
                    Event::ToolStarted { .. }
                    | Event::RoundCommitted { .. }
                    | Event::TurnStarted {}
                    | Event::TurnCompleted(_)
                    | Event::TurnFailed(_) => return Ok(images),
                    _ => {}
                }
            }
        }
        Ok(images)
    }

    fn archive(&mut self, archived: bool) -> Result<(), RpcError> {
        if self.failed {
            return Err(storage_error("previous write failed"));
        }
        if self.stored.meta.archived != archived {
            self.append(None, Event::SessionArchive { archived })?;
            if archived {
                if let Some(owner) = self.owner.upgrade() {
                    owner.monitors.cancel_session(&self.stored.meta.id);
                }
            }
        }
        Ok(())
    }

    fn fork(
        reader: &JournalReader,
        source_id: SessionId,
        policy: Option<paper_core::peer::ChildPolicy>,
        through: u64,
        name: Option<String>,
        state: &Path,
        catalog: &Mutex<Catalog>,
    ) -> Result<Value, RpcError> {
        let upper = reader.watermark();
        if !(1..=upper).contains(&through) {
            return Err(
                RpcError::new(-32602, format!("Fork sequence must be in 1..={upper}"))
                    .with_data(json!({"first":1,"last":upper})),
            );
        }
        // The reader is bounded by the watermark captured by the session task.
        let id = SessionId::fresh();
        let staging = state.join(format!(".fork-{}", id.0));
        let result = (|| {
            let journal = reader.copy_prefix(&staging, id.clone(), through)?;
            let mut fork = Stored::read(journal)?;
            if let Some(mut policy) = policy {
                policy.parent = None;
                let record = fork.journal.append(None, Event::ChildPolicy(policy))?;
                fork.record(&record)?;
            }
            let provenance = Provenance {
                source_id,
                through_seq: through,
            };
            Self::publish_copy(
                fork,
                provenance,
                name.unwrap_or(id.0),
                state,
                catalog,
                "This fork ends inside the original turn.",
            )
        })();
        let _ = std::fs::remove_dir_all(staging);
        result.map_err(storage_error)
    }

    pub(crate) fn publish_copy(
        mut fork: Stored,
        provenance: Provenance,
        name: String,
        state: &Path,
        catalog: &Mutex<Catalog>,
        reason: &str,
    ) -> std::io::Result<Value> {
        let id = fork.meta.id.clone();
        let record = fork
            .journal
            .append(None, Event::SessionForked(provenance))?;
        fork.record(&record)?;
        let record = fork
            .journal
            .append(None, Event::SessionArchive { archived: false })?;
        fork.record(&record)?;
        let record = fork.journal.append(
            None,
            Event::SessionMetadata {
                name,
                provider: fork.meta.provider.clone(),
            },
        )?;
        fork.record(&record)?;
        fork.recover(reason, false)?;
        fork.interrupt_monitors()?;
        fork.journal.sync()?;
        fork.write_memory()?;
        std::fs::File::open(fork.journal.directory())?.sync_all()?;
        let sessions = state.join("sessions");
        std::fs::rename(fork.journal.directory(), sessions.join(&id.0))?;
        std::fs::File::open(&sessions)?.sync_all()?;
        let mut fork = Stored::load(state, id.clone(), None)?;
        fork.index(&mut catalog.lock().expect("catalog"))?;
        Ok::<_, std::io::Error>(json!({"session_id":id, "metadata":fork.meta}))
    }

    fn schedule_count(&self) -> Result<usize, RpcError> {
        self.catalog
            .lock()
            .expect("catalog")
            .schedule_count(&self.stored.meta.id)
            .map_err(storage_error)
    }

    fn refresh_schedule_count(&mut self) -> Result<(), RpcError> {
        let count = self.schedule_count()?;
        if !self.stored.meta.archived {
            self.append(None, Event::ScheduleCount { count })?;
        }
        Ok(())
    }

    fn publish(&mut self, value: Value) {
        self.subscribers.retain(|subscriber| {
            if subscriber.events.is_closed() {
                return false;
            }
            if let Some(wake) = &subscriber.wake {
                wake.notify_one();
                return true;
            }
            match subscriber.events.try_send(value.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    subscriber.disconnected.cancel();
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        });
    }
}

pub(crate) fn storage_error(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(-32003, format!("Session journal storage error: {error}"))
}

fn public_record(mut record: paper_core::event::Record) -> paper_core::event::Record {
    record.hide_provider_state();
    record
}

#[cfg(test)]
mod activity_tests {
    use super::*;

    #[test]
    fn activity_start_skips_trailing_text_and_finds_the_turn_boundary() {
        let root = tempfile::tempdir().unwrap();
        let mut journal = Journal::create(root.path(), SessionId("ses_activity".into())).unwrap();
        for event in [
            Event::SessionCreated {
                cwd: "/tmp".into(),
                model: "deepseek-flash".into(),
                route: None,
            },
            Event::TurnStarted {},
            Event::ReasoningDelta {
                text: "Think".into(),
            },
            Event::ToolStarted {
                call_id: paper_core::ids::ToolCallId("call".into()),
                name: "fs.read".into(),
                arguments: json!({"path":"note.txt"}),
            },
            Event::TextDelta {
                text: "Visible response".into(),
            },
            Event::TextDelta {
                text: " continued".into(),
            },
        ] {
            journal.append(None, event).unwrap();
        }
        for before in [3, 5, 6] {
            let result = Session::activity_start(&journal.reader(), before).unwrap();
            assert_eq!(result["start"], 2, "before={before}");
        }
    }
}
