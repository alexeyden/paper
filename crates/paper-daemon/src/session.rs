use crate::{redact::Redactor, storage::Stored, turn::Worker};
use paper_core::{
    config::ContextLimits,
    event::{Event, Outcome, Record, Status, Terminal},
    ids::{SessionId, TurnId},
    rpc::{notification, RpcError, MAX_RESPONSE_BYTES},
    session::Provenance,
};
use paper_providers::Provider;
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
    Resume(Reply),
    Submission {
        id: String,
        reply: Reply,
    },
    Close(Reply),
    Fork {
        through: u64,
        state: PathBuf,
        reply: Reply,
    },
    Prompt {
        text: String,
        submission: Option<String>,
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
    Finished {
        id: TurnId,
        terminal: Option<Terminal>,
    },
}

#[derive(Clone)]
pub(crate) struct Settings {
    pub provider: Arc<dyn Provider>,
    pub state_lock: Arc<File>,
    pub max_steps: usize,
    pub context: ContextLimits,
    pub shell_path: Option<OsString>,
    pub redactor: Arc<Redactor>,
}

struct Active {
    id: TurnId,
    cancel: CancellationToken,
}

pub(crate) struct Session {
    stored: Stored,
    settings: Settings,
    catalog: Arc<Mutex<Catalog>>,
    subscribers: Vec<Subscriber>,
    active: Option<Active>,
    close: Vec<Reply>,
    failed: bool,
}

impl Session {
    pub(crate) fn create(
        id: SessionId,
        state: &Path,
        cwd: &Path,
        model: &str,
        name: Option<String>,
        settings: Settings,
        catalog: Arc<Mutex<Catalog>>,
    ) -> Result<(), RpcError> {
        let cwd = cwd
            .to_str()
            .ok_or_else(|| RpcError::new(-32602, "cwd must be valid UTF-8"))?;
        if settings.redactor.text(cwd) != cwd || settings.redactor.text(model) != model {
            return Err(RpcError::new(
                -32602,
                "cwd and model must be persistable without credentials",
            ));
        }
        let mut journal = Journal::create(state, id.clone()).map_err(storage_error)?;
        let creation = Event::SessionCreated {
            cwd: cwd.into(),
            model: model.into(),
        };
        journal.append(None, creation).map_err(storage_error)?;
        // Keep the legacy two-record creation shape for clients without a name.
        let event = match name {
            Some(name) => Event::SessionMetadata {
                name: settings.redactor.text(&name),
                provider: "deepseek".into(),
            },
            None => Event::SessionStatus {
                status: Status::Idle,
            },
        };
        journal.append(None, event).map_err(storage_error)?;
        let mut stored = Stored::read(journal).map_err(storage_error)?;
        stored
            .index(&mut catalog.lock().expect("catalog"))
            .map_err(storage_error)?;
        Ok(())
    }

    pub(crate) fn new(stored: Stored, settings: Settings, catalog: Arc<Mutex<Catalog>>) -> Self {
        Self {
            stored,
            settings,
            catalog,
            subscribers: Vec::new(),
            active: None,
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
                        self.handle(command, &weak, shutting_down, &background);
                        idle.as_mut().reset(tokio::time::Instant::now() + IDLE_TIMEOUT);
                    }
                    _ = &mut idle, if self.active.is_none() => {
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
        });
        tx
    }

    fn handle(
        &mut self,
        command: Command,
        sender: &mpsc::WeakSender<Command>,
        shutting_down: bool,
        background: &TaskTracker,
    ) {
        match command {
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
            Command::Submission { id, reply } => {
                let _ = reply.send(
                    self.stored
                        .submission(&id)
                        .map(|turn_id| json!({"turn_id":turn_id}))
                        .map_err(storage_error),
                );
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
                    let _ = reply.send(self.archive(true).map(|()| json!(self.stored.meta)));
                }
            }
            Command::Fork {
                through,
                state,
                reply,
            } => {
                let reader = self.stored.journal.reader();
                let source = self.stored.meta.id.clone();
                let catalog = self.catalog.clone();
                background.spawn_blocking(move || {
                    let _ = reply.send(Self::fork(&reader, source, through, &state, &catalog));
                });
            }
            Command::Prompt {
                text,
                submission,
                reply,
            } => {
                let result = sender
                    .upgrade()
                    .filter(|_| !shutting_down)
                    .ok_or_else(|| RpcError::new(-32005, "Daemon is stopping"))
                    .and_then(|sender| self.prompt(text, submission, sender));
                let _ = reply.send(result);
            }
            Command::Cancel { id, reply } => {
                let cancelled = self.matches(&id);
                if let Some(active) = self.active.as_ref().filter(|_| cancelled) {
                    active.cancel.cancel();
                }
                let _ = reply.send(Ok(json!({"cancelled":cancelled})));
            }
            Command::Persist { id, event, ack } => {
                let result = if self.matches(&id) {
                    self.append(Some(id), event)
                        .map(|record| record.seq)
                        .map_err(|_| ())
                } else {
                    Err(())
                };
                let _ = ack.send(result);
            }
            Command::Finished { id, terminal } if self.matches(&id) => {
                let interrupted = self
                    .active
                    .take()
                    .is_some_and(|active| active.cancel.is_cancelled());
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

    fn matches(&self, id: &TurnId) -> bool {
        self.active.as_ref().is_some_and(|active| &active.id == id)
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
            && cursor_token
                .as_ref()
                .is_some_and(|token| token != self.stored.cursor_token());
        let after = if reset {
            0
        } else {
            tail.map_or(after, |count| watermark.saturating_sub(count))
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
            events
        };
        let preferences = if paged {
            self.catalog
                .lock()
                .expect("catalog")
                .preferences(&self.stored.meta.id)
                .map_err(storage_error)?
        } else {
            Default::default()
        };
        let result = json!({
            "session_id":self.stored.meta.id, "watermark":watermark, "after":after,
            "cursor_token": self.stored.cursor_token(), "reset": reset,
            "active_turn_id": self.active.as_ref().map(|active| &active.id),
            "metadata": self.stored.meta, "preferences": preferences,
            "status": if self.active.is_some() { Status::Busy } else { Status::Idle },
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

    fn prompt(
        &mut self,
        text: String,
        submission: Option<String>,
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
        if let Some(active) = &self.active {
            return Err(
                RpcError::new(-32002, "Session is busy").with_data(json!({"turn_id":active.id}))
            );
        }
        if text.trim().is_empty() {
            return Err(RpcError::new(-32602, "Prompt must not be empty"));
        }
        let history = self.stored.history().map_err(storage_error)?;
        let id = TurnId::fresh();
        let text = self.settings.redactor.text(&text);
        let current = vec![paper_providers::Message::User(text.clone())];
        let accepted = match submission {
            Some(submission_id) => Event::PromptAccepted {
                submission_id,
                text,
            },
            None => Event::UserPrompt { text },
        };
        self.append(Some(id.clone()), accepted)?;
        self.append(Some(id.clone()), Event::TurnStarted {})?;
        self.append(
            Some(id.clone()),
            Event::SessionStatus {
                status: Status::Busy,
            },
        )?;
        let cancel = CancellationToken::new();
        self.active = Some(Active {
            id: id.clone(),
            cancel: cancel.clone(),
        });
        let worker = Worker {
            id: id.clone(),
            cwd: self.stored.meta.cwd.clone().into(),
            model: self.stored.meta.model.clone(),
            max_steps: self.settings.max_steps,
            context_window: self.settings.context.window(&self.stored.meta.model),
            compaction_threshold: self.settings.context.compaction_threshold,
            shell_path: self.settings.shell_path.clone(),
            provider: self.settings.provider.clone(),
            redactor: self.settings.redactor.clone(),
            cancel,
            session: sender,
        };
        tokio::spawn(worker.run(
            history.exchanges,
            history.memory,
            current,
            history.prompt_ratio,
        ));
        Ok(json!({"turn_id":id}))
    }

    fn append(&mut self, id: Option<TurnId>, event: Event) -> Result<Record, RpcError> {
        if self.failed {
            return Err(storage_error("previous write failed"));
        }
        let barrier = matches!(
            event,
            Event::UserPrompt { .. }
                | Event::PromptAccepted { .. }
                | Event::ToolStarted { .. }
                | Event::ToolCompleted { .. }
                | Event::RoundCommitted { .. }
                | Event::TurnCompleted(_)
                | Event::TurnFailed(_)
                | Event::SessionArchive { .. }
                | Event::SessionStatus {
                    status: Status::Busy
                }
                | Event::ContextCompacted { .. }
        );
        let index = matches!(
            event,
            Event::TurnCompleted(_)
                | Event::TurnFailed(_)
                | Event::SessionArchive { .. }
                | Event::SessionStatus {
                    status: Status::Busy
                }
                | Event::ContextCompacted { .. }
        );
        let memory = matches!(event, Event::ContextCompacted { .. });
        let result = (|| {
            let record = self.stored.journal.append(id.clone(), event)?;
            if barrier {
                self.stored.journal.sync()?;
            }
            self.stored.record(&record)?;
            if memory {
                self.stored.write_memory()?;
            }
            if index {
                self.stored
                    .index(&mut self.catalog.lock().expect("catalog"))?;
            }
            Ok::<_, std::io::Error>(record)
        })();
        match result {
            Ok(record) => {
                self.publish(notification("session.event", json!(record)));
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
        Ok(json!({"events":events,"through":events.last().map_or(after, |record| record.seq)}))
    }

    fn archive(&mut self, archived: bool) -> Result<(), RpcError> {
        if self.failed {
            return Err(storage_error("previous write failed"));
        }
        if self.stored.meta.archived != archived {
            self.append(None, Event::SessionArchive { archived })?;
        }
        Ok(())
    }

    fn fork(
        reader: &JournalReader,
        source_id: SessionId,
        through: u64,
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
            let provenance = Provenance {
                source_id,
                through_seq: through,
            };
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
                    name: id.0.clone(),
                    provider: fork.meta.provider.clone(),
                },
            )?;
            fork.record(&record)?;
            fork.recover("This fork ends inside the original turn.")?;
            fork.journal.sync()?;
            fork.write_memory()?;
            std::fs::File::open(fork.journal.directory())?.sync_all()?;
            let sessions = state.join("sessions");
            std::fs::rename(fork.journal.directory(), sessions.join(&id.0))?;
            std::fs::File::open(&sessions)?.sync_all()?;
            let mut fork = Stored::load(state, id.clone(), None)?;
            fork.index(&mut catalog.lock().expect("catalog"))?;
            Ok::<_, std::io::Error>(json!({"session_id":id, "metadata":fork.meta}))
        })();
        let _ = std::fs::remove_dir_all(staging);
        result.map_err(storage_error)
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
