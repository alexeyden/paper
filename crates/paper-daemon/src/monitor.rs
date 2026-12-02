use crate::{
    schedule::invalid,
    server::{forward, State},
    session::{Command, Session},
};
use paper_core::{
    event::Event,
    ids::{MonitorId, SessionId},
    monitor::{CompletionMode, Monitor, MonitorLine, MonitorStatus, Progress},
    rpc::RpcError,
};
use paper_tools::monitor::{Activity, Limits, RecentOutput, Source, Updates};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const WAIT_FOR_MONITOR: &str = "When your next step depends on this task, end your turn. Paper will wake this session with the outcome. No polling or scheduled wake is needed.";

#[derive(Default)]
pub(crate) struct Monitors {
    jobs: Mutex<HashMap<MonitorId, Job>>,
    stop: CancellationToken,
    tasks: TaskTracker,
}

struct Job {
    session: SessionId,
    cancel: CancellationToken,
    recent: RecentOutput,
    activity: Activity,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Start,
    List,
    Cancel,
    Tasks,
    Inspect,
    Progress,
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
    bytes: Option<u64>,
    total: Option<u64>,
    completion: Option<CompletionMode>,
    max_runtime_secs: Option<u32>,
    inactivity_timeout_secs: Option<u32>,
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
        let limits = Limits {
            max_runtime: monitor_duration(request.max_runtime_secs, "max_runtime_secs")?,
            inactivity: monitor_duration(
                request.inactivity_timeout_secs,
                "inactivity_timeout_secs",
            )?,
        };
        if !matches!(request.action, Action::Start)
            && (limits.max_runtime.is_some() || limits.inactivity.is_some())
        {
            return Err(invalid("Monitor limits apply only when starting a task"));
        }
        match request.action {
            Action::Tasks => Ok(json!({"tasks":self.stored.tasks()})),
            Action::Inspect => {
                let id = request.id.ok_or_else(|| invalid("Expected a task ID"))?;
                let task = self
                    .stored
                    .monitors()
                    .get(&id)
                    .ok_or_else(|| invalid("Unknown task ID"))?;
                let recent = monitors
                    .jobs
                    .lock()
                    .expect("monitor jobs")
                    .get(&id)
                    .filter(|job| job.session == session)
                    .map(|job| job.recent.clone());
                let mut lines: Vec<_> = match recent {
                    Some(recent) => recent
                        .lock()
                        .expect("monitor recent output")
                        .iter()
                        .cloned()
                        .collect(),
                    None => self
                        .stored
                        .monitor_recent(&id)
                        .into_iter()
                        .flatten()
                        .cloned()
                        .collect(),
                };
                redact_lines(&mut lines, &self.settings.redactor);
                let mut result = json!({"task":task,"output":lines});
                if start_seq.is_some()
                    && task.status == MonitorStatus::Running
                    && task.outcome.is_none()
                {
                    result["next_step"] = json!(WAIT_FOR_MONITOR);
                }
                Ok(result)
            }
            Action::Progress => {
                let id = request.id.ok_or_else(|| invalid("Expected a task ID"))?;
                let progress = Progress {
                    bytes: request
                        .bytes
                        .ok_or_else(|| invalid("Expected transferred bytes"))?,
                    total: request.total,
                };
                let updated = self.monitor_progress(id, progress)?;
                Ok(json!({"updated":updated}))
            }
            Action::List => {
                let mut list: Vec<_> = self.stored.monitors().values().collect();
                list.sort_by(|a, b| a.id.0.cmp(&b.id.0));
                Ok(json!({"monitors":list}))
            }
            Action::Cancel => {
                let id = request.id.ok_or_else(|| invalid("Expected a monitor ID"))?;
                let jobs = monitors.jobs.lock().expect("monitor jobs");
                let job = jobs.get(&id).filter(|job| job.session == session);
                if let Some(job) = job {
                    job.cancel.cancel();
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
                let completion = request.completion.unwrap_or(match &source {
                    Source::Shell(_) => CompletionMode::Exit,
                    Source::WebSocket(_) => CompletionMode::Signal,
                });
                let mut jobs = monitors.jobs.lock().expect("monitor jobs");
                if monitors.stop.is_cancelled() {
                    return Err(invalid("Daemon is closing"));
                }
                if jobs.len() >= 64
                    || jobs.values().filter(|job| job.session == session).count() >= 8
                {
                    return Err(invalid("Monitor limit reached"));
                }
                let id = MonitorId(format!("mon_{}", uuid::Uuid::new_v4().simple()));
                let monitor = Monitor {
                    version: 1,
                    id: id.clone(),
                    name,
                    source: Some(self.settings.redactor.text(match &source {
                        Source::Shell(command) | Source::WebSocket(command) => command,
                    })),
                    progress: None,
                    completion: Some(completion),
                    outcome: None,
                    expired: None,
                    status: MonitorStatus::Running,
                    exit_code: None,
                    detail: None,
                    dropped_bytes: 0,
                    dropped_lines: 0,
                };
                let turn = start_seq.and_then(|_| self.active_id().cloned());
                self.append(turn, Event::MonitorChanged(monitor.clone()))?;
                let cancel = monitors.stop.child_token();
                let recent = RecentOutput::default();
                let activity = Activity::new(limits);
                jobs.insert(
                    id,
                    Job {
                        session: session.clone(),
                        cancel: cancel.clone(),
                        recent: recent.clone(),
                        activity: activity.clone(),
                    },
                );
                let state = owner.clone();
                let cwd = self.stored.meta.cwd.clone();
                let path = self.settings.shell_path();
                let redactor = self.settings.redactor.clone();
                let mut started = json!(monitor);
                if start_seq.is_some() {
                    started["next_step"] = json!(WAIT_FOR_MONITOR);
                }
                let monitor_id = monitor.id.clone();
                monitors.tasks.spawn(async move {
                    let (output, mut lines) = mpsc::channel(64);
                    let (updates_tx, mut updates_rx) = watch::channel(Updates::default());
                    let run = paper_tools::monitor::run(monitor, source, cwd.as_ref(), path.as_deref(), retry, cancel, output, updates_tx, recent.clone(), activity);
                    tokio::pin!(run);
                    let mut pending = Vec::new();
                    let tick = tokio::time::sleep(Duration::from_millis(100));
                    tokio::pin!(tick);
                    let mut completion_sent = false;
                    let terminal = loop {
                        tokio::select! {
                            terminal = &mut run => break terminal,
                            Some(line) = lines.recv(), if pending.len() < 64 => pending.push(line),
                            _ = &mut tick => {
                                state.monitor_output(&session, &monitor_id, std::mem::take(&mut pending), &redactor).await;
                                if updates_rx.has_changed().unwrap_or(false) {
                                    let updates = updates_rx.borrow_and_update().clone();
                                    completion_sent |= state.monitor_updates(&session, &monitor_id, updates, completion_sent, &redactor).await;
                                }
                                tick.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(100));
                            }
                        }
                    };
                    while let Ok(line) = lines.try_recv() { pending.push(line); }
                    state.monitor_output(&session, &monitor_id, pending, &redactor).await;
                    let updates = updates_rx.borrow_and_update().clone();
                    state.monitor_updates(&session, &monitor_id, updates, completion_sent, &redactor).await;
                    let mut tail: Vec<_> = recent.lock().expect("monitor recent output").iter().cloned().collect();
                    if !tail.is_empty() {
                        redact_lines(&mut tail, &redactor);
                        let _ = state.monitor_event(&session, Event::MonitorTail {id:monitor_id.clone(), lines:tail}).await;
                    }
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

    pub(super) fn monitor_progress(
        &mut self,
        id: MonitorId,
        progress: Progress,
    ) -> Result<bool, RpcError> {
        if !progress.valid() {
            return Err(invalid(
                "Progress requires a positive total at least as large as transferred bytes",
            ));
        }
        let task = self
            .stored
            .monitors()
            .get(&id)
            .ok_or_else(|| invalid("Unknown task ID"))?;
        if task.task_status() != MonitorStatus::Running
            || task
                .progress
                .is_some_and(|old| old == progress || old.bytes > progress.bytes)
        {
            return Ok(false);
        }
        if let Some(owner) = self.owner.upgrade() {
            if let Some(job) = owner.monitors.jobs.lock().expect("monitor jobs").get(&id) {
                job.activity.progress(progress.bytes);
            }
        }
        self.append(None, Event::MonitorProgress { id, progress })?;
        Ok(true)
    }
}

impl Monitors {
    pub(crate) fn cancel_session(&self, session: &SessionId) {
        for job in self.jobs.lock().expect("monitor jobs").values() {
            if &job.session == session {
                job.cancel.cancel();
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
    async fn monitor_updates(
        self: &Arc<Self>,
        session: &SessionId,
        id: &MonitorId,
        updates: Updates,
        completion_sent: bool,
        redactor: &crate::redact::Redactor,
    ) -> bool {
        if let Some(progress) = updates.progress {
            let _ = self
                .monitor_event(
                    session,
                    Event::MonitorProgress {
                        id: id.clone(),
                        progress,
                    },
                )
                .await;
        }
        if let Some(mut outcome) = updates.completion.filter(|_| !completion_sent) {
            outcome.detail = outcome
                .detail
                .map(|detail| redactor.text(&detail).chars().take(512).collect());
            return self
                .monitor_event(
                    session,
                    Event::MonitorFinished {
                        id: id.clone(),
                        outcome,
                    },
                )
                .await
                .is_ok();
        }
        false
    }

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
        redact_lines(&mut lines, redactor);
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

fn monitor_duration(seconds: Option<u32>, field: &str) -> Result<Option<Duration>, RpcError> {
    match seconds {
        Some(0) => Err(invalid(format!(
            "{field} must be a positive number of seconds"
        ))),
        Some(seconds) => Ok(Some(Duration::from_secs(u64::from(seconds)))),
        None => Ok(None),
    }
}

fn redact_lines(lines: &mut [MonitorLine], redactor: &crate::redact::Redactor) {
    for line in lines {
        let length = line.text.len();
        line.text = redactor.text(&line.text);
        if line.text.len() > length {
            line.text.truncate(line.text.floor_char_boundary(length));
            line.truncated = true;
        }
    }
}
