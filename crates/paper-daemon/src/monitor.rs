use crate::{
    schedule::invalid,
    server::{forward, State},
    session::{Command, Session},
};
use paper_core::{
    event::Event,
    ids::{MonitorId, SessionId},
    monitor::{Monitor, MonitorLine, MonitorStatus},
    rpc::RpcError,
};
use paper_tools::monitor::Source;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

#[derive(Default)]
pub(crate) struct Monitors {
    jobs: Mutex<HashMap<MonitorId, (SessionId, CancellationToken)>>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Start,
    List,
    Cancel,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    action: Action,
    id: Option<MonitorId>,
    name: Option<String>,
    command: Option<String>,
    url: Option<String>,
    #[serde(default)]
    retry: Option<bool>,
}

impl Session {
    pub(super) fn monitor_operation(
        &mut self,
        args: Value,
        start_seq: Option<u64>,
    ) -> Result<Value, RpcError> {
        let request: Request = serde_json::from_value(args).map_err(invalid)?;
        let owner = self
            .owner
            .upgrade()
            .ok_or_else(|| invalid("Daemon is stopping"))?;
        let monitors = &owner.monitors;
        let session = self.stored.meta.id.clone();
        match request.action {
            Action::List => {
                let mut list: Vec<_> = self.stored.monitors().values().collect();
                list.sort_by(|a, b| a.id.0.cmp(&b.id.0));
                Ok(json!({"monitors":list}))
            }
            Action::Cancel => {
                let id = request.id.ok_or_else(|| invalid("Expected a monitor ID"))?;
                let jobs = monitors.jobs.lock().expect("monitor jobs");
                let job = jobs.get(&id).filter(|(owner, _)| *owner == session);
                if let Some((_, cancel)) = job {
                    cancel.cancel();
                }
                Ok(json!({"cancelled":job.is_some()}))
            }
            Action::Start => {
                if self.stored.meta.archived || monitors.stop.is_cancelled() {
                    return Err(invalid("Session or daemon is closing"));
                }
                let name = request
                    .name
                    .filter(|name| !name.trim().is_empty() && name.len() <= 256)
                    .ok_or_else(|| invalid("Expected a monitor name up to 256 bytes"))?;
                let source = match (request.command, request.url) {
                    (Some(command), None)
                        if !command.trim().is_empty()
                            && command.len() <= 64 * 1024
                            && !command.contains('\0') =>
                    {
                        Source::Shell(command)
                    }
                    (None, Some(url))
                        if url.len() <= 4096
                            && reqwest::Url::parse(&url).is_ok_and(|url| {
                                matches!(url.scheme(), "ws" | "wss")
                                    && url.host().is_some()
                                    && url.username().is_empty()
                                    && url.password().is_none()
                            }) =>
                    {
                        Source::WebSocket(url)
                    }
                    _ => {
                        return Err(invalid(
                            "Provide exactly one shell command or WebSocket URL",
                        ))
                    }
                };
                let retry = request
                    .retry
                    .unwrap_or(matches!(source, Source::WebSocket(_)));
                let mut jobs = monitors.jobs.lock().expect("monitor jobs");
                if monitors.stop.is_cancelled() {
                    return Err(invalid("Daemon is closing"));
                }
                if jobs.len() >= 64
                    || jobs.values().filter(|(owner, _)| *owner == session).count() >= 8
                {
                    return Err(invalid("Monitor limit reached"));
                }
                let id = MonitorId(format!("mon_{}", uuid::Uuid::new_v4().simple()));
                let monitor = Monitor {
                    version: 1,
                    id: id.clone(),
                    name,
                    status: MonitorStatus::Running,
                    exit_code: None,
                    detail: None,
                    dropped_bytes: 0,
                    dropped_lines: 0,
                };
                let turn = start_seq.and_then(|_| self.active_id().cloned());
                self.append(turn, Event::MonitorChanged(monitor.clone()))?;
                let cancel = monitors.stop.child_token();
                jobs.insert(id, (session.clone(), cancel.clone()));
                let state = owner.clone();
                let cwd = self.stored.meta.cwd.clone();
                let path = self.settings.shell_path.clone();
                let redactor = self.settings.redactor.clone();
                let started = json!(monitor);
                let monitor_id = monitor.id.clone();
                monitors.tasks.spawn(async move {
                    let (output, mut lines) = mpsc::channel(64);
                    let run = paper_tools::monitor::run(monitor, source, cwd.as_ref(), path.as_deref(), retry, cancel, output);
                    tokio::pin!(run);
                    let mut pending = Vec::new();
                    let tick = tokio::time::sleep(Duration::from_millis(100));
                    tokio::pin!(tick);
                    let terminal = loop {
                        tokio::select! {
                            terminal = &mut run => break terminal,
                            Some(line) = lines.recv(), if pending.len() < 64 => pending.push(line),
                            _ = &mut tick => {
                                state.monitor_output(&session, &monitor_id, std::mem::take(&mut pending), &redactor).await;
                                tick.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(100));
                            }
                        }
                    };
                    while let Ok(line) = lines.try_recv() { pending.push(line); }
                    state.monitor_output(&session, &monitor_id, pending, &redactor).await;
                    let mut terminal = terminal;
                    terminal.detail = terminal.detail.map(|detail| redactor.text(&detail));
                    let _ = state.monitor_event(&session, Event::MonitorChanged(terminal)).await;
                    state.monitors.jobs.lock().expect("monitor jobs").remove(&monitor_id);
                });
                drop(jobs);
                Ok(started)
            }
        }
    }
}

impl Monitors {
    pub(crate) fn cancel_session(&self, session: &SessionId) {
        for (owner, cancel) in self.jobs.lock().expect("monitor jobs").values() {
            if owner == session {
                cancel.cancel();
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        {
            let _jobs = self.jobs.lock().expect("monitor jobs");
            self.stop.cancel();
            self.tasks.close();
        }
        self.tasks.wait().await;
    }
}

impl State {
    async fn monitor_output(
        self: &Arc<Self>,
        session: &SessionId,
        id: &MonitorId,
        mut lines: Vec<MonitorLine>,
        redactor: &crate::redact::Redactor,
    ) {
        if lines.is_empty() {
            return;
        }
        for line in &mut lines {
            let mut end = line.text.len();
            line.text = redactor.text(&line.text);
            if line.text.len() > end {
                while !line.text.is_char_boundary(end) {
                    end -= 1;
                }
                line.text.truncate(end);
                line.truncated = true;
            }
        }
        let _ = self
            .monitor_event(
                session,
                Event::MonitorOutput {
                    id: id.clone(),
                    lines,
                },
            )
            .await;
    }

    async fn monitor_event(
        self: &Arc<Self>,
        session: &SessionId,
        event: Event,
    ) -> Result<Value, RpcError> {
        forward(&self.session(session)?, |reply| Command::MonitorEvent {
            event,
            reply,
        })
        .await
    }
}
