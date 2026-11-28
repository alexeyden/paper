use crate::{redact::Redactor, session::Command};
use futures_util::StreamExt;
use paper_core::{
    event::{Event, Outcome, Terminal},
    ids::{ToolCallId, TurnId},
};
use paper_providers::{CompletionRequest, Message, Provider, ProviderEvent, StopReason};
use serde_json::Value;
use std::{ffi::OsString, path::PathBuf, sync::Arc};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const INSTRUCTIONS: &str = "You are Paper, a local coding assistant. Use the registered tools to work in the session's working directory and report the result.";
const MAX_ROUND_TEXT_BYTES: usize = 32 * 1024 * 1024;

pub(crate) struct Worker {
    pub id: TurnId,
    pub cwd: PathBuf,
    pub model: String,
    pub max_steps: usize,
    pub shell_path: Option<OsString>,
    pub provider: Arc<dyn Provider>,
    pub redactor: Arc<Redactor>,
    pub cancel: CancellationToken,
    pub session: mpsc::Sender<Command>,
}

enum End {
    Cancelled,
    Limit,
    Provider(String),
    Storage,
}

impl Worker {
    pub(crate) async fn run(self, mut history: Vec<Message>) {
        let terminal = |outcome, message| Terminal {
            interrupted: false,
            outcome,
            message,
        };
        let terminal = match self.complete(&mut history).await {
            Ok(()) => Some(terminal(Outcome::Success, None)),
            Err(End::Cancelled) => Some(Terminal::cancelled()),
            Err(End::Limit) => Some(terminal(
                Outcome::StepLimit,
                Some(format!("Turn exceeded the {} round limit", self.max_steps)),
            )),
            Err(End::Provider(message)) => Some(terminal(
                Outcome::ProviderFailure,
                Some(self.redactor.text(&message)),
            )),
            Err(End::Storage) => None,
        };
        let _ = self
            .session
            .send(Command::Finished {
                id: self.id,
                history,
                terminal,
            })
            .await;
    }

    async fn store(&self, event: Event) -> Result<(), End> {
        let (ack, written) = oneshot::channel();
        self.session
            .send(Command::Persist {
                id: self.id.clone(),
                event,
                ack,
            })
            .await
            .map_err(|_| End::Storage)?;
        written
            .await
            .map_err(|_| End::Storage)?
            .map_err(|_| End::Storage)
    }

    fn check_cancel(&self) -> Result<(), End> {
        if self.cancel.is_cancelled() {
            Err(End::Cancelled)
        } else {
            Ok(())
        }
    }

    async fn complete(&self, history: &mut Vec<Message>) -> Result<(), End> {
        for _ in 0..self.max_steps {
            self.check_cancel()?;
            let request = CompletionRequest {
                instructions: INSTRUCTIONS.into(),
                history: history.clone(),
                tools: paper_tools::definitions(),
                model: self.model.clone(),
            };
            let provider = self.provider.stream(request, self.cancel.clone());
            let mut stream = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(End::Cancelled),
                stream = provider => stream.map_err(|e| End::Provider(format!("{e:#}")))?,
            };
            let mut calls = Vec::new();
            let mut text = TranscriptText::default();
            let mut reasoning = TranscriptText::default();
            let finish = loop {
                let item = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => break Err(End::Cancelled),
                    event = stream.next() => event,
                };
                match item {
                    Some(Ok(ProviderEvent::TextDelta(delta))) => {
                        if let Err(error) = self.delta(&mut text, delta, false).await {
                            break Err(error);
                        }
                    }
                    Some(Ok(ProviderEvent::ReasoningDelta(delta))) => {
                        if let Err(error) = self.delta(&mut reasoning, delta, true).await {
                            break Err(error);
                        }
                    }
                    Some(Ok(ProviderEvent::ToolCall(call))) => calls.push(call),
                    Some(Ok(ProviderEvent::Usage(usage))) => {
                        self.store(Event::Usage(usage)).await?
                    }
                    Some(Ok(ProviderEvent::Done(stop))) => break Ok(stop),
                    Some(Err(e)) => break Err(End::Provider(format!("{e:#}"))),
                    None => {
                        break Err(End::Provider(
                            "Provider stream ended before completion".into(),
                        ))
                    }
                }
            };
            drop(stream);
            self.flush(&mut text, false).await?;
            self.flush(&mut reasoning, true).await?;
            let stop = finish?;
            self.check_cancel()?;
            match stop {
                StopReason::Stop if calls.is_empty() => {
                    history.push(Message::Assistant {
                        text: text.full,
                        reasoning: reasoning.full,
                        calls,
                    });
                    return Ok(());
                }
                StopReason::ToolCalls if !calls.is_empty() => {}
                _ => return Err(End::Provider(format!("Provider ended with {stop:?}"))),
            }

            let mut dispatched = Vec::new();
            let mut results = Vec::new();
            for call in calls {
                if self.cancel.is_cancelled() {
                    break;
                }
                let mut arguments = serde_json::from_str(&call.arguments)
                    .unwrap_or_else(|_| Value::String(call.arguments.clone()));
                self.redactor.value(&mut arguments);
                let stored_id = ToolCallId(self.redactor.text(&call.id.0));
                self.store(Event::ToolStarted {
                    call_id: stored_id.clone(),
                    name: self.redactor.text(&call.name),
                    arguments,
                })
                .await?;
                let mut result = paper_tools::dispatch(
                    &call,
                    &self.cwd,
                    &self.cancel,
                    self.shell_path.as_deref(),
                )
                .await;
                if let Some(data) = &mut result.data {
                    self.redactor.value(data);
                }
                if let Some(error) = &mut result.error {
                    error.message = self.redactor.text(&error.message);
                }
                self.store(Event::ToolCompleted {
                    call_id: stored_id,
                    name: self.redactor.text(&call.name),
                    result: result.clone(),
                })
                .await?;
                dispatched.push(call.clone());
                results.push(Message::Tool { call, result });
            }
            if !dispatched.is_empty() {
                history.push(Message::Assistant {
                    text: text.full,
                    reasoning: reasoning.full,
                    calls: dispatched,
                });
                history.extend(results);
            }
            self.check_cancel()?;
        }
        self.check_cancel()?;
        Err(End::Limit)
    }

    async fn delta(
        &self,
        target: &mut TranscriptText,
        delta: String,
        reasoning: bool,
    ) -> Result<(), End> {
        if target.full.len() + delta.len() > MAX_ROUND_TEXT_BYTES {
            return Err(End::Provider("Provider round exceeded text limit".into()));
        }
        target.full.push_str(&delta);
        target.pending.push_str(&delta);
        let safe = self.redactor.stream(&mut target.pending, false);
        self.emit(safe, reasoning).await
    }

    async fn flush(&self, target: &mut TranscriptText, reasoning: bool) -> Result<(), End> {
        let safe = self.redactor.stream(&mut target.pending, true);
        self.emit(safe, reasoning).await
    }

    async fn emit(&self, text: String, reasoning: bool) -> Result<(), End> {
        if text.is_empty() {
            return Ok(());
        }
        let event = if reasoning {
            Event::ReasoningDelta { text }
        } else {
            Event::TextDelta { text }
        };
        self.store(event).await
    }
}

#[derive(Default)]
struct TranscriptText {
    full: String,
    pending: String,
}
