use crate::{redact::Redactor, turn::Worker};
use paper_core::{
    event::{Event, Outcome, Record, Status, Terminal},
    ids::{SessionId, TurnId},
    rpc::{notification, RpcError, MAX_RESPONSE_BYTES},
};
use paper_providers::{Message, Provider};
use paper_session::Journal;
use serde_json::{json, Value};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub(crate) type Reply = oneshot::Sender<Result<Value, RpcError>>;

pub(crate) struct Subscriber {
    pub id: u64,
    pub events: mpsc::Sender<Value>,
    pub disconnected: CancellationToken,
}

pub(crate) enum Command {
    Attach {
        after: u64,
        subscriber: Subscriber,
        reply: Reply,
    },
    Detach(u64),
    Prompt {
        text: String,
        reply: Reply,
    },
    Cancel {
        id: TurnId,
        reply: Reply,
    },
    Persist {
        id: TurnId,
        event: Event,
        ack: oneshot::Sender<Result<(), ()>>,
    },
    Finished {
        id: TurnId,
        history: Vec<Message>,
        terminal: Option<Terminal>,
    },
}

#[derive(Clone)]
pub(crate) struct Settings {
    pub provider: Arc<dyn Provider>,
    pub max_steps: usize,
    pub shell_path: Option<OsString>,
    pub redactor: Arc<Redactor>,
}

struct Active {
    id: TurnId,
    cancel: CancellationToken,
}

pub(crate) struct Session {
    id: SessionId,
    cwd: PathBuf,
    model: String,
    settings: Settings,
    journal: Journal,
    subscribers: Vec<Subscriber>,
    active: Option<Active>,
    history: Vec<Message>,
    failed: bool,
}

impl Session {
    pub(crate) fn create(
        id: SessionId,
        state: &Path,
        cwd: PathBuf,
        model: String,
        settings: Settings,
    ) -> Result<Self, RpcError> {
        let journal = Journal::create(state, id.clone()).map_err(|_| storage_error())?;
        let mut session = Self {
            id,
            cwd,
            model,
            settings,
            journal,
            subscribers: Vec::new(),
            active: None,
            history: Vec::new(),
            failed: false,
        };
        session.append(
            None,
            Event::SessionCreated {
                cwd: session
                    .settings
                    .redactor
                    .text(&session.cwd.to_string_lossy()),
                model: session.settings.redactor.text(&session.model),
            },
        )?;
        session.append(
            None,
            Event::SessionStatus {
                status: Status::Idle,
            },
        )?;
        Ok(session)
    }

    pub(crate) fn spawn(
        mut self,
        tasks: &TaskTracker,
        shutdown: CancellationToken,
    ) -> mpsc::Sender<Command> {
        let (tx, mut rx) = mpsc::channel(64);
        // Weak sender lets the task exit if its owner drops the registry.
        let weak = tx.downgrade();
        tasks.spawn(async move {
            let mut shutting_down = false;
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
                        self.handle(command, &weak, shutting_down);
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
    ) {
        match command {
            Command::Attach {
                after,
                subscriber,
                reply,
            } => {
                let _ = reply.send(self.attach(after, subscriber));
            }
            Command::Detach(id) => self.subscribers.retain(|subscriber| subscriber.id != id),
            Command::Prompt { text, reply } => {
                let result = sender
                    .upgrade()
                    .filter(|_| !shutting_down)
                    .ok_or_else(|| RpcError::new(-32005, "Daemon is stopping"))
                    .and_then(|sender| self.prompt(text, sender));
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
                    self.append(Some(id), event).map(|_| ()).map_err(|_| ())
                } else {
                    Err(())
                };
                let _ = ack.send(result);
            }
            Command::Finished {
                id,
                history,
                terminal,
            } if self.matches(&id) => {
                let interrupted = self
                    .active
                    .take()
                    .is_some_and(|active| active.cancel.is_cancelled());
                self.history = history;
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
            }
            Command::Finished { .. } => {}
        }
    }

    fn matches(&self, id: &TurnId) -> bool {
        self.active.as_ref().is_some_and(|active| &active.id == id)
    }

    fn attach(&mut self, after: u64, subscriber: Subscriber) -> Result<Value, RpcError> {
        if self.failed {
            return Err(storage_error());
        }
        let watermark = self.journal.watermark();
        if after > watermark {
            return Err(RpcError::new(
                -32602,
                "Requested sequence exceeds session watermark",
            ));
        }
        let events = self
            .journal
            .read_after(after)
            .map_err(|_| storage_error())?;
        let result = json!({
            "session_id":self.id, "watermark":watermark,
            "status": if self.active.is_some() { Status::Busy } else { Status::Idle },
            "events":events
        });
        if serde_json::to_vec(&result)
            .map_err(|_| storage_error())?
            .len()
            > MAX_RESPONSE_BYTES - 1024
        {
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

    fn prompt(&mut self, text: String, sender: mpsc::Sender<Command>) -> Result<Value, RpcError> {
        if self.failed {
            return Err(storage_error());
        }
        if self.active.is_some() {
            return Err(RpcError::new(-32002, "Session is busy"));
        }
        if text.trim().is_empty() {
            return Err(RpcError::new(-32602, "Prompt must not be empty"));
        }
        let id = TurnId::fresh();
        self.append(
            Some(id.clone()),
            Event::UserPrompt {
                text: self.settings.redactor.text(&text),
            },
        )?;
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
        self.history.push(Message::User(text));
        let worker = Worker {
            id: id.clone(),
            cwd: self.cwd.clone(),
            model: self.model.clone(),
            max_steps: self.settings.max_steps,
            shell_path: self.settings.shell_path.clone(),
            provider: self.settings.provider.clone(),
            redactor: self.settings.redactor.clone(),
            cancel,
            session: sender,
        };
        tokio::spawn(worker.run(std::mem::take(&mut self.history)));
        Ok(json!({"turn_id":id}))
    }

    fn append(&mut self, id: Option<TurnId>, event: Event) -> Result<Record, RpcError> {
        if self.failed {
            return Err(storage_error());
        }
        match self.journal.append(id.clone(), event) {
            Ok(record) => {
                self.publish(notification("session.event", json!(record)));
                Ok(record)
            }
            Err(_) => {
                self.failed = true;
                self.publish(notification(
                    "session.error",
                    json!({"session_id":self.id,"turn_id":id,"error":storage_error()}),
                ));
                Err(storage_error())
            }
        }
    }

    fn publish(&mut self, value: Value) {
        self.subscribers.retain(
            |subscriber| match subscriber.events.try_send(value.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    subscriber.disconnected.cancel();
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            },
        );
    }
}

fn storage_error() -> RpcError {
    RpcError::new(-32003, "Session journal storage error")
}
