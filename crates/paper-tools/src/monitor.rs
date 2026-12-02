use crate::shell;
use futures_util::StreamExt;
use paper_core::monitor::{
    Completion, CompletionMode, Limit, Monitor, MonitorLine, MonitorStatus, Progress,
};
use std::{
    collections::VecDeque,
    ffi::OsStr,
    io,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    sync::{mpsc, watch},
    time::{sleep_until, Instant},
};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};
use tokio_util::sync::CancellationToken;

const PROGRESS_PREFIX: &[u8] = b"PAPER_PROGRESS ";
const MAX_LINE: usize = 4096;
const MAX_RETAINED: usize = 128 * 1024;
const MAX_LINES: usize = 512;

pub enum Source {
    Shell(String),
    WebSocket(String),
}

pub type RecentOutput = Arc<Mutex<VecDeque<MonitorLine>>>;

#[derive(Default, Clone)]
pub struct Updates {
    pub progress: Option<Progress>,
    pub completion: Option<Completion>,
}

#[derive(Clone)]
pub struct Activity {
    updates: watch::Sender<(Instant, u64)>,
    start: Instant,
    limits: Limits,
}

impl Activity {
    pub fn new(limits: Limits) -> Self {
        let start = Instant::now();
        Self {
            updates: watch::channel((start, 0)).0,
            start,
            limits,
        }
    }

    fn observed(&self) {
        self.record(None);
    }

    pub fn progress(&self, bytes: u64) {
        self.record(Some(bytes));
    }

    fn record(&self, bytes: Option<u64>) {
        if let Some(inactivity) = self.limits.inactivity {
            self.updates.send_if_modified(|(last, highest)| {
                let now = Instant::now();
                if now >= *last + inactivity || bytes.is_some_and(|bytes| bytes <= *highest) {
                    return false;
                }
                if let Some(bytes) = bytes {
                    *highest = bytes;
                }
                *last = now;
                true
            });
        }
    }

    async fn expired(&self) -> Limit {
        let mut updates = self.updates.subscribe();
        let runtime = self
            .limits
            .max_runtime
            .map(|duration| self.start + duration);
        loop {
            let last = updates.borrow_and_update().0;
            let deadline = runtime
                .map(|at| (at, Limit::MaxRuntime))
                .into_iter()
                .chain(
                    self.limits
                        .inactivity
                        .map(|duration| (last + duration, Limit::Inactivity)),
                )
                .min_by_key(|(at, _)| *at);
            let Some((at, limit)) = deadline else {
                return std::future::pending().await;
            };
            if at <= Instant::now()
                && (limit == Limit::MaxRuntime || !updates.has_changed().unwrap_or(false))
            {
                return limit;
            }
            tokio::select! {
                _ = updates.changed() => {}
                _ = sleep_until(at) => {}
            }
        }
    }
}

#[derive(Clone, Default)]
pub struct Limits {
    pub max_runtime: Option<Duration>,
    pub inactivity: Option<Duration>,
}

pub async fn run(
    mut monitor: Monitor,
    source: Source,
    cwd: &Path,
    path: Option<&OsStr>,
    retry: bool,
    cancel: CancellationToken,
    output: mpsc::Sender<MonitorLine>,
    updates: watch::Sender<Updates>,
    recent: RecentOutput,
    activity: Activity,
) -> Monitor {
    let mut capture = Capture {
        output,
        activity: activity.clone(),
        updates,
        signal_completion: monitor.completion == Some(CompletionMode::Signal),
        recent,
        bytes: 0,
        lines: 0,
        dropped_lines: 0,
        dropped_bytes: 0,
        notice_sent: false,
    };
    let expired = {
        let work = supervise(
            &mut monitor,
            &source,
            cwd,
            path,
            retry,
            &cancel,
            &mut capture,
        );
        tokio::pin!(work);
        tokio::select! {
            biased;
            limit = activity.expired() => {
                if cancel.is_cancelled() {
                    work.await;
                    None
                } else {
                    cancel.cancel();
                    work.await;
                    Some(limit)
                }
            }
            () = &mut work => None,
        }
    };
    if let Some(limit) = expired {
        monitor.status = MonitorStatus::Failed;
        monitor.expired = Some(limit);
        monitor.exit_code = None;
        monitor.detail = Some(limit.detail().into());
    }
    monitor.dropped_bytes = capture.dropped_bytes;
    monitor.dropped_lines = capture.dropped_lines;
    monitor
}

async fn supervise(
    monitor: &mut Monitor,
    source: &Source,
    cwd: &Path,
    path: Option<&OsStr>,
    retry: bool,
    cancel: &CancellationToken,
    capture: &mut Capture,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let result = match source {
            Source::Shell(script) => command(cwd, path, script, cancel, capture).await,
            Source::WebSocket(url) => websocket(url, cancel, capture).await,
        };
        match result {
            _ if cancel.is_cancelled() => {
                monitor.status = MonitorStatus::Cancelled;
                break;
            }
            Ok(Some(0)) | Ok(None) => {
                monitor.status = MonitorStatus::Exited;
                monitor.exit_code = result.ok().flatten();
                break;
            }
            Ok(code) => {
                monitor.status = MonitorStatus::Failed;
                monitor.exit_code = code;
            }
            Err(error) => {
                monitor.status = MonitorStatus::Failed;
                monitor.detail = Some(error.to_string());
            }
        }
        if !retry {
            break;
        }
        tokio::select! {
            _ = cancel.cancelled() => { monitor.status = MonitorStatus::Cancelled; break; }
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(60));
        monitor.exit_code = None;
        monitor.detail = None;
    }
}

struct Capture {
    activity: Activity,
    output: mpsc::Sender<MonitorLine>,
    updates: watch::Sender<Updates>,
    signal_completion: bool,
    recent: RecentOutput,
    bytes: usize,
    lines: usize,
    dropped_lines: u64,
    dropped_bytes: u64,
    notice_sent: bool,
}

impl Capture {
    fn push(&mut self, stream: &str, bytes: &[u8], omitted: u64) {
        if omitted == 0 {
            if let Some(frame) = bytes
                .strip_prefix(b"PAPER_COMPLETE ")
                .filter(|_| self.signal_completion)
            {
                if let Ok(completion) = serde_json::from_slice::<Completion>(frame) {
                    self.activity.observed();
                    self.updates.send_if_modified(|update| {
                        if update.completion.is_some() {
                            return false;
                        }
                        update.completion = Some(completion);
                        true
                    });
                    return;
                }
            }
            if let Some(frame) = bytes.strip_prefix(PROGRESS_PREFIX) {
                if let Ok(progress) = serde_json::from_slice::<Progress>(frame) {
                    if progress.valid() {
                        self.activity.progress(progress.bytes);
                        self.updates
                            .send_modify(|update| update.progress = Some(progress));
                        return;
                    }
                }
            }
        }
        self.activity.observed();
        self.notice();
        let text = String::from_utf8_lossy(bytes);
        let mut end = text.len().min(MAX_LINE);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let omitted = omitted.saturating_add((text.len() - end) as u64);
        let text = &text[..end];
        let line = MonitorLine {
            stream: stream.into(),
            text: text.to_owned(),
            truncated: omitted > 0,
        };
        {
            let mut recent = self.recent.lock().expect("monitor recent output");
            if recent.len() >= 24 {
                recent.pop_front();
            }
            recent.push_back(line.clone());
        }
        if self.lines < MAX_LINES - 1 && self.bytes + text.len() <= MAX_RETAINED - 64 {
            let len = line.text.len();
            if self.output.try_send(line).is_ok() {
                self.bytes += len;
                self.lines += 1;
                self.dropped_bytes = self.dropped_bytes.saturating_add(omitted);
                return;
            }
        }
        self.dropped_bytes = self
            .dropped_bytes
            .saturating_add(bytes.len() as u64 + omitted);
        self.dropped_lines = self.dropped_lines.saturating_add(1);
        self.notice();
    }

    fn notice(&mut self) {
        if !self.notice_sent && (self.dropped_lines > 0 || self.dropped_bytes > 0) {
            self.notice_sent = self
                .output
                .try_send(MonitorLine {
                    stream: "monitor".into(),
                    text: "Output truncated. Monitoring continues.".into(),
                    truncated: false,
                })
                .is_ok();
        }
    }
}

#[derive(Default)]
struct Line {
    bytes: Vec<u8>,
    omitted: u64,
}

impl Line {
    fn feed(&mut self, stream: &str, chunk: &[u8], capture: &mut Capture) {
        for part in chunk.split_inclusive(|&byte| byte == b'\n') {
            let line = part.strip_suffix(b"\n").unwrap_or(part);
            let take = line.len().min(MAX_LINE - self.bytes.len());
            self.bytes.extend_from_slice(&line[..take]);
            self.omitted = self.omitted.saturating_add((line.len() - take) as u64);
            if part.ends_with(b"\n") {
                capture.push(
                    stream,
                    self.bytes.strip_suffix(b"\r").unwrap_or(&self.bytes),
                    self.omitted,
                );
                self.bytes.clear();
                self.omitted = 0;
            } else if self.omitted > 0
                || !(PROGRESS_PREFIX.starts_with(&self.bytes)
                    || self.bytes.starts_with(PROGRESS_PREFIX))
            {
                // A subprocess can stay active without ever writing a newline.
                capture.activity.observed();
            }
        }
    }

    fn finish(self, stream: &str, capture: &mut Capture) {
        if !self.bytes.is_empty() || self.omitted > 0 {
            capture.push(stream, &self.bytes, self.omitted);
        }
    }
}

async fn command(
    cwd: &Path,
    path: Option<&OsStr>,
    script: &str,
    cancel: &CancellationToken,
    capture: &mut Capture,
) -> io::Result<Option<i32>> {
    let mut command = shell::command(cwd, script, path);
    #[cfg(target_os = "linux")]
    {
        let parent = std::process::id();
        // SAFETY: only async-signal-safe syscalls run in the child before exec.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
    }
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let mut child = command.spawn()?;
    let group = child.id().expect("spawned child PID") as libc::pid_t;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut out = Line::default();
    let mut err = Line::default();
    let mut out_buffer = [0; 8192];
    let mut err_buffer = [0; 8192];
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "Monitor cancelled")),
        result = async {
            let (mut more_out, mut more_err) = (true, true);
            while more_out || more_err {
                tokio::select! {
                    read = stdout.read(&mut out_buffer), if more_out => {
                        let size = read?;
                        more_out = size > 0;
                        out.feed("stdout", &out_buffer[..size], capture);
                    }
                    read = stderr.read(&mut err_buffer), if more_err => {
                        let size = read?;
                        more_err = size > 0;
                        err.feed("stderr", &err_buffer[..size], capture);
                    }
                }
            }
            let status = child.wait().await?;
            Ok(Some(status.code().unwrap_or(-1)))
        } => result,
    };
    if result.is_err() {
        // SAFETY: the unreaped child still owns this process group.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
        let _ = child.wait().await;
    }
    out.finish("stdout", capture);
    err.finish("stderr", capture);
    result
}

async fn websocket(
    url: &str,
    cancel: &CancellationToken,
    capture: &mut Capture,
) -> io::Result<Option<i32>> {
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(64 * 1024);
    config.max_frame_size = Some(64 * 1024);
    let mut socket = tokio::select! {
        _ = cancel.cancelled() => return Ok(None),
        result = tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async_with_config(url, Some(config), false)) =>
            result.map_err(io::Error::other)?.map_err(io::Error::other)?.0,
    };
    loop {
        let message = tokio::select! {
            _ = cancel.cancelled() => return Ok(None),
            message = socket.next() => message,
        };
        match message {
            Some(Ok(Message::Text(text))) => {
                capture.activity.observed();
                for line in text.split('\n') {
                    let take = line.len().min(MAX_LINE);
                    capture.push(
                        "websocket",
                        &line.as_bytes()[..take],
                        (line.len() - take) as u64,
                    );
                }
            }
            Some(Ok(Message::Binary(_))) => capture.activity.observed(),
            Some(Ok(Message::Close(_))) | None => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "WebSocket disconnected",
                ))
            }
            Some(Err(error)) => return Err(io::Error::other(error)),
            _ => {}
        }
    }
}
