use crate::{Output, Selection};
use anyhow::{bail, ensure, Context, Result};
use paper_core::{
    config::Paths,
    event::{Event, Outcome, Record, Status, Usage},
    ids::{SessionId, TurnId},
    rpc::{
        self, Attached, RpcError, Snapshot, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, PROTOCOL_VERSION,
    },
    session::SessionMeta,
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    env,
    future::Future,
    io,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{
        unix::{OwnedReadHalf, OwnedWriteHalf},
        UnixStream,
    },
    signal::unix::{signal, SignalKind},
    time::{sleep, timeout},
};

pub async fn run(
    prompt: String,
    resume: Option<String>,
    selection: Selection,
    output: Output,
) -> Result<u8> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut stdout = tokio::io::stdout();
    let (mut client, attached) = tokio::select! {
        biased;
        _ = interrupt.recv() => {
            report_interrupt(&mut stdout, output, None, None, "", None, Cancellation::NotRequested).await?;
            return Ok(interrupted());
        }
        prepared = Client::headless(resume.as_deref(), &selection) => prepared?,
    };
    let (session, mut seq, cursor_token) = attached;
    let submission = client.paged.then(SessionId::fresh);
    let sent = tokio::select! {
        biased;
        _ = interrupt.recv() => {
            report_interrupt(&mut stdout, output, Some(&session), None, "", None, Cancellation::NotRequested).await?;
            return Ok(interrupted());
        }
        sent = client.start_call("session.prompt", json!({"session_id":session,"text":prompt,"submission_id":submission})) => sent,
    };
    let accepted = match sent {
        Ok(sent) => tokio::select! {
            biased;
            _ = interrupt.recv() => {
                let mut turn = None;
                let cancellation = interrupt_after(async {
                    let id = client.accepted_turn(sent).await?;
                    turn = Some(id.clone());
                    client.cancel(&session, &id).await
                }).await;
                report_interrupt(&mut stdout, output, Some(&session), turn.as_ref(), "", None, cancellation).await?;
                return Ok(130);
            }
            accepted = async {
                if submission.is_some() {
                    timeout(Duration::from_secs(3), client.accepted_turn(sent)).await?
                } else {
                    client.accepted_turn(sent).await
                }
            } => accepted,
        },
        Err(error) if error.downcast_ref::<io::Error>().is_some() => Err(error),
        Err(error) => return Err(error),
    };
    let mut baseline = None;
    let turn = match accepted {
        Ok(turn) => turn,
        Err(error) if error.downcast_ref::<RemoteError>().is_none() && submission.is_some() => {
            eprintln!("paper: Prompt acceptance unknown. Reconnecting to check submission.");
            let (mut restored, attachment) = reconnect(&session, seq, cursor_token.as_ref())
                .await
                .context("Prompt acceptance is unknown")?;
            let result = restored
                .call(
                    "session.submission",
                    json!({
                        "session_id":session, "submission_id":submission,
                    }),
                )
                .await?;
            let turn: Option<TurnId> = serde_json::from_value(result["turn_id"].clone())?;
            baseline = Some(attachment);
            client = restored;
            turn.context("Paper found no accepted submission")?
        }
        Err(error) => return Err(error),
    };
    let mut text = String::new();
    let mut usage: Option<Usage> = None;
    loop {
        let received = tokio::select! {
            biased;
            _ = interrupt.recv() => {
                let cancellation = interrupt_after(async {
                    if client.paged {
                        Client::handshake().await?.cancel(&session, &turn).await
                    } else {
                        client.cancel(&session, &turn).await
                    }
                }).await;
                report_interrupt(&mut stdout, output, Some(&session), Some(&turn), &text, usage.as_ref(), cancellation).await?;
                return Ok(130);
            }
            frame = client.replay_next(&mut baseline, seq) => frame,
        };
        let message = match received {
            Ok(frame) => frame,
            Err(error) if client.paged && error.downcast_ref::<RemoteError>().is_none() => {
                let (restored, attachment) = reconnect(&session, seq, cursor_token.as_ref())
                    .await
                    .with_context(|| {
                        format!(
                            "Lost connection to session {} during turn {}",
                            session.0, turn.0
                        )
                    })?;
                client = restored;
                baseline = Some(attachment);
                continue;
            }
            Err(error) => return Err(error),
        };
        match message["method"].as_str() {
            Some("session.event") => {
                let record: Record = serde_json::from_value(message["params"].clone())?;
                if record.session_id != session {
                    continue;
                }
                ensure!(
                    seq.checked_add(1) == Some(record.seq),
                    "Session event sequence gap"
                );
                seq = record.seq;
                if record.turn_id.as_ref() != Some(&turn) {
                    continue;
                }
                if output == Output::StreamJson
                    && !matches!(record.event, Event::TurnCompleted(_) | Event::TurnFailed(_))
                {
                    write_json(&mut stdout, &json!({"type":"event","record":record})).await?;
                }
                match record.event {
                    Event::TextDelta { text: delta } if output == Output::Text => {
                        stdout.write_all(delta.as_bytes()).await?;
                        stdout.flush().await?;
                    }
                    Event::TextDelta { text: delta } => text.push_str(&delta),
                    Event::QuestionWaiting(question) if output == Output::Text => {
                        eprintln!(
                            "paper: waiting for question {} in session {}",
                            question.id.0, session.0
                        );
                    }
                    Event::Usage(received) => {
                        usage.get_or_insert_with(Usage::default).add(&received);
                    }
                    Event::TurnCompleted(terminal) | Event::TurnFailed(terminal) => {
                        if output != Output::Text {
                            write_json(
                                &mut stdout,
                                &json!({
                                    "type":"terminal", "session_id":session, "turn_id":turn,
                                    "seq":record.seq, "outcome":terminal.outcome,
                                    "text":text, "usage":usage, "interrupted":terminal.interrupted,
                                    "message":terminal.message, "failure":terminal.failure,
                                }),
                            )
                            .await?;
                        }
                        if terminal.outcome == Outcome::Success {
                            return Ok(0);
                        }
                        eprintln!(
                            "paper: {}",
                            terminal.message.as_deref().unwrap_or("Turn failed")
                        );
                        return Ok(if terminal.outcome == Outcome::Cancelled {
                            130
                        } else {
                            1
                        });
                    }
                    _ => {}
                }
            }
            Some("session.error") if message["params"]["session_id"] == session.0 => {
                return rpc_failure(&message["params"]["error"]);
            }
            Some("connection.error") => return rpc_failure(&message["params"]),
            _ => {}
        }
    }
}

pub(crate) async fn write_json(
    stdout: &mut (impl tokio::io::AsyncWrite + Unpin),
    value: &Value,
) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    stdout.write_all(&line).await?;
    stdout.flush().await?;
    Ok(())
}

async fn report_interrupt(
    stdout: &mut (impl tokio::io::AsyncWrite + Unpin),
    output: Output,
    session: Option<&SessionId>,
    turn: Option<&TurnId>,
    text: &str,
    usage: Option<&Usage>,
    cancellation: Cancellation,
) -> Result<()> {
    if output != Output::Text {
        write_json(
            stdout,
            &json!({
                "type":"terminal","outcome":"interrupted","session_id":session,"turn_id":turn,
                "text":text,"usage":usage,"interrupted":true,"source":"client",
                "cancellation":cancellation,"daemon_outcome":null,
            }),
        )
        .await?;
    }
    Ok(())
}

async fn reconnect(
    session: &SessionId,
    after: u64,
    cursor_token: Option<&SessionId>,
) -> Result<(Client, Baseline)> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = interrupt.recv() => bail!("Interrupted while reconnecting to paperd"),
        result = timeout(Duration::from_secs(5), async {
            loop {
                let attempt = timeout(Duration::from_millis(750), async {
                    let mut client = Client::handshake().await?;
                    let baseline = client.baseline(session, after, None, cursor_token).await?;
                    Ok::<_, anyhow::Error>((client, baseline))
                }).await;
                match attempt {
                    Ok(Ok((_, baseline))) if baseline.reset => bail!("The session journal changed since this client last read it"),
                    Ok(Ok(opened)) => return Ok(opened),
                    Ok(Err(error)) if error.downcast_ref::<RemoteError>().is_some() => return Err(error),
                    _ => sleep(Duration::from_millis(100)).await,
                }
            }
        }) => result.context("Timed out reconnecting to paperd")?,
    }
}

fn interrupted() -> u8 {
    eprintln!("paper: Turn interrupted");
    130
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Cancellation {
    NotRequested,
    Requested,
    NotAccepted,
    Unconfirmed,
}

async fn interrupt_after(cancellation: impl Future<Output = Result<bool>>) -> Cancellation {
    match timeout(Duration::from_secs(3), cancellation).await {
        Ok(Ok(true)) => {
            eprintln!("paper: Turn interrupted");
            Cancellation::Requested
        }
        Ok(Ok(false)) => {
            eprintln!("paper: Daemon did not accept cancellation for this turn");
            Cancellation::NotAccepted
        }
        Ok(Err(error)) => {
            eprintln!("paper: Could not confirm cancellation: {error:#}");
            Cancellation::Unconfirmed
        }
        Err(_) => {
            eprintln!("paper: Timed out confirming cancellation");
            Cancellation::Unconfirmed
        }
    }
}

#[derive(Debug)]
pub(crate) enum ConnectionError {
    Socket { path: PathBuf, source: io::Error },
    WrongOwner,
    StartingDaemon,
}

impl ConnectionError {
    pub(crate) fn daemon_missing(&self) -> bool {
        matches!(self, Self::Socket { source, .. }
            if matches!(source.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
    }
}

impl std::fmt::Display for ConnectionError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Socket { path, source } => {
                write!(
                    out,
                    "Could not connect to paperd at {}: {source}",
                    path.display()
                )
            }
            Self::WrongOwner => out.write_str("The paperd socket is owned by another user"),
            Self::StartingDaemon => out.write_str("Could not start paperd"),
        }
    }
}
impl std::error::Error for ConnectionError {}

#[derive(Debug)]
pub(crate) struct RemoteError(pub RpcError);

impl std::fmt::Display for RemoteError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.message.fmt(out)
    }
}
impl std::error::Error for RemoteError {}

pub(crate) fn rpc_failure<T>(value: &Value) -> Result<T> {
    Err(RemoteError(serde_json::from_value(value.clone())?).into())
}

#[derive(serde::Deserialize)]
pub(crate) struct Baseline {
    pub session_id: SessionId,
    pub watermark: u64,
    pub after: u64,
    pub generation: u64,
    pub cursor_token: SessionId,
    pub reset: bool,
    pub status: Status,
    pub active_turn_id: Option<TurnId>,
    pub preferences: HashMap<String, bool>,
    pub metadata: Option<paper_core::session::SessionMeta>,
    pub question: Option<paper_core::question::WaitingQuestion>,
    #[serde(default)]
    pub tasks: Vec<paper_core::monitor::Monitor>,
    #[serde(default)]
    pub schedule_count: usize,
    #[serde(skip)]
    pub history_windows: bool,
}

#[derive(serde::Deserialize)]
pub(crate) struct HistoryPage {
    through: u64,
    pub events: Vec<Record>,
    pub preferences: HashMap<String, bool>,
    #[serde(default)]
    pub images: Vec<(u64, String, String)>,
}

pub(crate) struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    pending: Vec<u8>,
    notifications: VecDeque<Value>,
    records: VecDeque<Record>,
    pub(crate) paged: bool,
    pub(crate) history_windows: bool,
    pub(crate) account_status: bool,
    model_presets: bool,
    pub(crate) active_agents: bool,
    generations: HashMap<SessionId, u64>,
    next_id: u64,
}

impl Client {
    pub(crate) async fn handshake() -> Result<Self> {
        let paths = Paths::resolve()?;
        let mut client = Self::connect(&paths.socket).await?;
        let hello = client
            .call(
                "initialize",
                json!({
                    "clientInfo":{"name":"paper-cli","version":env!("CARGO_PKG_VERSION")},
                    "protocolVersion":PROTOCOL_VERSION
                }),
            )
            .await?;
        ensure!(
            hello["protocolVersion"] == PROTOCOL_VERSION && hello["serverInfo"]["name"] == "paperd",
            "Incompatible paperd handshake"
        );
        client
            .send(rpc::notification("initialized", json!({})))
            .await?;
        client.paged = hello["attachFormats"]
            .as_array()
            .is_some_and(|formats| formats.contains(&json!(1)));
        client.history_windows = client.paged && hello["historyWindows"] == true;
        client.active_agents = hello["activeAgents"] == true;
        client.model_presets = hello["modelPresets"] == true;
        client.account_status = hello["accountStatus"] == true;
        Ok(client)
    }

    async fn headless(
        resume: Option<&str>,
        selection: &Selection,
    ) -> Result<(Self, (SessionId, u64, Option<SessionId>))> {
        let mut client = Self::handshake().await?;
        let session = match resume {
            Some(name) => client.resume(name, selection).await?.id,
            None => client.create(selection).await?,
        };
        let (watermark, token) = if client.paged {
            let baseline = client.baseline(&session, 0, Some(0), None).await?;
            client.ready(&baseline).await?;
            (baseline.watermark, Some(baseline.cursor_token))
        } else {
            (client.legacy_attach(session.clone()).await?.watermark, None)
        };
        Ok((client, (session, watermark, token)))
    }

    pub(crate) async fn create(&mut self, selection: &Selection) -> Result<SessionId> {
        self.create_session(selection, false).await
    }

    pub(crate) async fn create_session(
        &mut self,
        selection: &Selection,
        reuse_last_model: bool,
    ) -> Result<SessionId> {
        ensure!(
            self.model_presets || (selection.preset.is_none() && selection.preset_from.is_none()),
            "Restart paperd to enable model presets"
        );
        let cwd = match &selection.cwd {
            Some(cwd) => std::fs::canonicalize(cwd).context("Invalid cwd")?,
            None => env::current_dir()?,
        };
        let cwd = cwd
            .to_str()
            .context("Working directory must be valid UTF-8")?;
        let mut params = serde_json::to_value(selection)?;
        params["cwd"] = json!(cwd);
        if reuse_last_model {
            params["reuse_last_model"] = json!(true);
        }
        let created = self.call("session.create", params).await?;
        Ok(serde_json::from_value(created["session_id"].clone())?)
    }

    pub(crate) async fn resolve(&mut self, name: &str) -> Result<SessionMeta> {
        Ok(serde_json::from_value(
            self.call("session.resolve", json!({"session_id":name}))
                .await?,
        )?)
    }

    pub(crate) async fn resume(
        &mut self,
        name: &str,
        selection: &Selection,
    ) -> Result<SessionMeta> {
        let mut params = serde_json::to_value(selection)?;
        params["session_id"] = json!(name);
        Ok(serde_json::from_value(
            self.call("session.resume", params).await?,
        )?)
    }

    pub(crate) async fn baseline(
        &mut self,
        session: &SessionId,
        after: u64,
        tail: Option<u64>,
        cursor_token: Option<&SessionId>,
    ) -> Result<Baseline> {
        ensure!(self.paged, "Daemon does not support paged attach");
        let mut baseline: Baseline = serde_json::from_value(
            self.call(
                "session.attach",
                json!({
                    "session_id":session,"last_event_id":after,"format":1,"tail":tail,"cursor_token":cursor_token
                }),
            )
            .await?,
        )?;
        ensure!(
            baseline.session_id == *session && baseline.after <= baseline.watermark,
            "Invalid attachment replay bounds"
        );
        self.generations
            .insert(session.clone(), baseline.generation);
        baseline.history_windows = self.history_windows;
        Ok(baseline)
    }

    pub(crate) async fn page(&mut self, baseline: &Baseline, after: u64) -> Result<Vec<Record>> {
        let page = self.call("session.page", json!({
            "session_id":baseline.session_id, "generation":baseline.generation, "after":after,
        })).await?;
        let through = page["through"].as_u64().context("Missing page watermark")?;
        let events: Vec<Record> = serde_json::from_value(page["events"].clone())?;
        check_coverage(&events, &baseline.session_id, after, through)?;
        ensure!(
            through > after && through <= baseline.watermark,
            "Invalid replay page range"
        );
        Ok(events)
    }

    pub(crate) async fn ready(&mut self, baseline: &Baseline) -> Result<()> {
        self.call("session.ready", json!({
            "session_id":baseline.session_id, "generation":baseline.generation, "after":baseline.watermark,
        })).await?;
        Ok(())
    }

    pub(crate) async fn activity_start(
        &mut self,
        session: &SessionId,
        token: &SessionId,
        before: u64,
    ) -> Result<u64> {
        let result = self
            .call(
                "session.activity_start",
                json!({"session_id":session,"cursor_token":token,"before":before}),
            )
            .await?;
        let start = result["start"].as_u64().context("Missing activity start")?;
        ensure!(start < before, "Invalid activity start");
        Ok(start)
    }

    pub(crate) async fn history_page(
        &mut self,
        session: &SessionId,
        token: &SessionId,
        after: u64,
        limit: u64,
        trailing_images: bool,
    ) -> Result<HistoryPage> {
        let result = self
            .call(
                "session.history",
                json!({
                    "session_id":session, "cursor_token":token, "after":after, "through":limit,
                    "trailing_images":trailing_images,
                }),
            )
            .await?;
        let page: HistoryPage = serde_json::from_value(result)?;
        ensure!(
            page.through > after && page.through <= limit,
            "Invalid history page range"
        );
        check_coverage(&page.events, session, after, page.through)?;
        Ok(page)
    }

    pub(crate) async fn legacy_attach(&mut self, session: SessionId) -> Result<Attached> {
        let snapshot: Snapshot = serde_json::from_value(
            self.call("session.attach", json!({"session_id": session}))
                .await?,
        )?;
        ensure!(
            snapshot.session_id.is_none_or(|value| value == session),
            "Mismatched attached session"
        );
        Ok(Attached {
            session_id: session,
            watermark: snapshot.watermark,
            status: snapshot.status.unwrap_or(Status::Idle),
            events: snapshot.events,
        })
    }

    pub(crate) async fn next(&mut self) -> Result<Value> {
        self.next_with_timeout(Duration::from_secs(45)).await
    }

    async fn next_with_timeout(&mut self, read_timeout: Duration) -> Result<Value> {
        loop {
            if let Some(record) = self.records.pop_front() {
                return Ok(rpc::notification("session.event", json!(record)));
            }
            let frame = match self.notifications.pop_front() {
                Some(frame) => frame,
                None => timeout(read_timeout, self.read())
                    .await
                    .context("Daemon live stream timed out")??,
            };
            if frame["method"] != "session.events" {
                return Ok(frame);
            }
            let params = &frame["params"];
            let session: SessionId = serde_json::from_value(params["session_id"].clone())?;
            if self.generations.get(&session).copied() != params["generation"].as_u64() {
                anyhow::bail!("Live batch attachment generation changed");
            }
            let before = params["from"]
                .as_u64()
                .and_then(|seq| seq.checked_sub(1))
                .context("Invalid live batch start")?;
            let through = params["through"]
                .as_u64()
                .context("Missing live batch watermark")?;
            let events = serde_json::from_value::<Vec<Record>>(params["events"].clone())?;
            check_coverage(&events, &session, before, through)?;
            self.records.extend(events);
        }
    }

    async fn accepted_turn(&mut self, id: u64) -> Result<TurnId> {
        let accepted = self.response(id).await?;
        Ok(serde_json::from_value(accepted["turn_id"].clone())?)
    }

    async fn cancel(&mut self, session: &SessionId, turn: &TurnId) -> Result<bool> {
        let result = self
            .call(
                "session.cancel",
                json!({"session_id":session,"turn_id":turn}),
            )
            .await?;
        result["cancelled"]
            .as_bool()
            .context("Missing cancellation result")
    }

    async fn connect(path: &Path) -> Result<Self> {
        let socket = UnixStream::connect(path)
            .await
            .map_err(|source| ConnectionError::Socket {
                path: path.to_owned(),
                source,
            })?;
        // SAFETY: geteuid is a side-effect-free process credential query.
        if socket.peer_cred()?.uid() != unsafe { libc::geteuid() } {
            return Err(ConnectionError::WrongOwner.into());
        }
        let (reader, writer) = socket.into_split();
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
            pending: Vec::new(),
            notifications: VecDeque::new(),
            records: VecDeque::new(),
            next_id: 0,
            paged: false,
            history_windows: false,
            account_status: false,
            model_presets: false,
            active_agents: false,
            generations: HashMap::new(),
        })
    }

    async fn send(&mut self, value: Value) -> Result<()> {
        let mut frame = serde_json::to_vec(&value)?;
        ensure!(
            frame.len() < MAX_REQUEST_BYTES,
            "RPC request exceeds frame limit"
        );
        frame.push(b'\n');
        self.writer.write_all(&frame).await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<Value> {
        let frame = rpc::read_frame(&mut self.reader, &mut self.pending, MAX_RESPONSE_BYTES)
            .await?
            .context("Daemon disconnected")?;
        let frame: Value = serde_json::from_slice(&frame)?;
        ensure!(frame["jsonrpc"] == "2.0", "Invalid daemon RPC frame");
        Ok(frame)
    }

    async fn replay_next(&mut self, replay: &mut Option<Baseline>, after: u64) -> Result<Value> {
        if let Some(baseline) = replay {
            if after == baseline.watermark {
                self.ready(baseline).await?;
                *replay = None;
            } else if self.records.is_empty() {
                let events = self.page(baseline, after).await?;
                self.records.extend(events);
            }
        }
        self.notification().await
    }

    async fn notification(&mut self) -> Result<Value> {
        let frame = self.next().await?;
        ensure!(
            frame["method"].is_string(),
            "Unexpected daemon RPC response"
        );
        Ok(frame)
    }

    pub(crate) async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.start_call(method, params).await?;
        self.response(id).await
    }

    pub(crate) async fn start_call(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        Ok(id)
    }

    async fn response(&mut self, id: u64) -> Result<Value> {
        loop {
            let frame = self.read().await?;
            if frame["method"].is_string() {
                if frame["method"] == "connection.heartbeat" {
                    continue;
                }
                if frame["method"] == "connection.error" {
                    return rpc_failure(&frame["params"]);
                }
                ensure!(
                    self.notifications.len() < 128,
                    "Too many pending session events"
                );
                self.notifications.push_back(frame);
                continue;
            }
            ensure!(frame["id"] == id, "Unexpected daemon response ID");
            return match frame.get("error") {
                Some(error) => rpc_failure(error),
                None => frame
                    .get("result")
                    .cloned()
                    .context("RPC response missing result"),
            };
        }
    }
}

fn check_coverage(events: &[Record], session: &SessionId, after: u64, through: u64) -> Result<()> {
    let mut seen = after;
    for record in events {
        ensure!(
            record.session_id == *session && seen.checked_add(1) == Some(record.seq),
            "Session event sequence gap"
        );
        seen = record.seq;
    }
    ensure!(seen == through, "Session event coverage mismatch");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(stream: UnixStream) -> Client {
        let (reader, writer) = stream.into_split();
        Client {
            reader: BufReader::new(reader),
            writer,
            pending: Vec::new(),
            notifications: VecDeque::new(),
            records: VecDeque::new(),
            next_id: 0,
            paged: true,
            history_windows: true,
            account_status: false,
            model_presets: false,
            active_agents: false,
            generations: HashMap::from([(SessionId("ses_live".into()), 1)]),
        }
    }

    #[tokio::test]
    async fn changed_live_generation_is_an_error_instead_of_a_silent_filter() {
        let (local, mut remote) = UnixStream::pair().unwrap();
        let mut client = client(local);
        let frame = rpc::notification(
            "session.events",
            json!({
                "session_id":"ses_live","generation":2,"from":1,"through":0,"events":[]
            }),
        );
        remote
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        let error = client.next().await.unwrap_err();
        assert!(error.to_string().contains("generation changed"));
    }

    #[tokio::test]
    async fn rpc_response_ignores_connection_heartbeats() {
        let (local, mut remote) = UnixStream::pair().unwrap();
        let mut client = client(local);
        let heartbeat = rpc::notification("connection.heartbeat", json!({}));
        let response = rpc::response(json!(0), Ok(json!({"ok":true})));
        remote
            .write_all(format!("{heartbeat}\n{response}\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(client.response(0).await.unwrap(), json!({"ok":true}));
        assert!(client.notifications.is_empty());
    }
}
