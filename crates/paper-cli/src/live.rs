use crate::{
    client::{rpc_failure, Baseline, Client, ConnectionError},
    commands::{session_list, start_daemon},
    slash::Source,
    Selection,
};
use anyhow::{Context, Result};
use paper_blocks::Transcript;
use paper_core::{
    event::{Event, Record},
    ids::{SessionId, TurnId},
    session::SessionMeta,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    io::{BufRead, BufReader},
    path::Path,
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};

pub enum Command {
    Suggest(Source),
    Prompt { text: String, submission: SessionId },
    Cancel(TurnId),
    Operation { method: &'static str, args: Value },
    New(Selection),
    Fork(Option<String>),
    List,
    Agents(String),
    Resume(String),
}

pub enum PromptReceipt {
    Started(TurnId),
    Finished,
    Queued,
    Missing,
}

impl PromptReceipt {
    fn parse(value: &Value) -> Result<Self> {
        if value["queued"] == true {
            return Ok(Self::Queued);
        }
        anyhow::ensure!(
            value["settled"] != true,
            "Queued message was closed before delivery"
        );
        Ok(match serde_json::from_value(value["turn_id"].clone())? {
            Some(id) => Self::Started(id),
            None => Self::Missing,
        })
    }
}

pub enum Message {
    Suggestions(SessionId, Source, Option<Vec<(String, String)>>),
    ActiveAgents(Vec<String>),
    Prompt(Result<PromptReceipt>),
    Cancel(Result<bool>),
    Operation(&'static str, Result<Value>),
    Open {
        result: Result<Opened>,
        created: bool,
    },
    List(Result<Vec<SessionMeta>>),
    Notice(Value),
    Reconnecting(String),
    Reconnected(Baseline),
    Reset(Transcript),
    Disconnected(anyhow::Error),
}

pub struct Opened {
    pub transcript: Transcript,
    pub preferences: HashMap<String, bool>,
    pub cursor_token: Option<SessionId>,
    pub history_windows: bool,
    pub tasks: Vec<paper_core::monitor::Monitor>,
    pub schedule_count: usize,
}

enum Pending {
    ActiveAgents,
    Prompt(SessionId, tokio::time::Instant),
    Cancel,
    Operation(&'static str),
}

pub struct Live {
    pub send: mpsc::Sender<Command>,
    pub receive: mpsc::Receiver<Message>,
    task: JoinHandle<()>,
}

impl Live {
    pub fn new(
        client: Client,
        session: SessionId,
        sequence: u64,
        cursor_token: Option<SessionId>,
    ) -> Self {
        let (send, commands) = mpsc::channel(16);
        let (messages, receive) = mpsc::channel(256);
        let task = tokio::spawn(async move {
            if let Err(error) =
                run(client, session, sequence, cursor_token, commands, &messages).await
            {
                let _ = messages.send(Message::Disconnected(error)).await;
            }
        });
        Self {
            send,
            receive,
            task,
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn fork(source: &SessionId, sequence: u64, name: Option<String>) -> Result<(Client, Opened)> {
    let mut client = handshake().await?;
    let result = client
        .call(
            "session.fork",
            json!({
                "source_id": source, "through_seq": sequence, "name": name
            }),
        )
        .await?;
    let id: SessionId = serde_json::from_value(result["session_id"].clone())?;
    let context = format!("Fork created. Use /resume {} to open it", id.0);
    attach(client, id).await.context(context)
}

pub async fn open(
    name: Option<&str>,
    resume: bool,
    selection: &Selection,
) -> Result<(Client, Opened)> {
    let mut client = connect().await?;
    let id = match name {
        Some(name) if resume => client.resume(name, selection).await?.id,
        Some(name) => client.resolve(name).await?.id,
        None => client.create(selection).await?,
    };
    attach(client, id).await
}

#[derive(Clone)]
pub struct Startup {
    pub selection: Selection,
    pub created: Option<SessionId>,
    pub resume: Option<SessionId>,
}

impl Startup {
    pub fn session(&self) -> Option<&SessionId> {
        self.resume.as_ref().or(self.created.as_ref())
    }

    pub async fn open(&mut self) -> Result<(Client, Opened)> {
        let mut client = connect().await?;
        let id = match (&self.resume, &self.created) {
            (Some(id), _) => client.resume(&id.0, &self.selection).await?.id,
            (None, Some(id)) => id.clone(),
            (None, None) => {
                let id = client.create_session(&self.selection, true).await?;
                self.created = Some(id.clone());
                id
            }
        };
        attach(client, id).await
    }
}

pub async fn stored_sessions() -> Result<Vec<SessionMeta>> {
    let mut client = connect().await?;
    list_sessions(&mut client).await
}

async fn suggestions(session: &SessionId, source: Source) -> Result<Vec<(String, String)>> {
    let mut client = Client::handshake().await?;
    let (method, field) = match source {
        Source::Sessions => {
            return Ok(list_sessions(&mut client)
                .await?
                .into_iter()
                .map(|s| (s.name, s.cwd))
                .collect())
        }
        Source::Skills => ("skill.list", "skills"),
        Source::Presets => ("session.preset", "presets"),
    };
    let value = client.call(method, json!({"session_id":session})).await?;
    Ok(value[field]
        .as_array()
        .context("Missing completions")?
        .iter()
        .filter_map(|row| {
            let name = row["name"].as_str()?;
            let description = if source == Source::Skills {
                &row["description"]
            } else {
                &row["main"]["selection"]["model"]
            };
            Some((name.into(), description.as_str().unwrap_or_default().into()))
        })
        .collect())
}

async fn list_sessions(client: &mut Client) -> Result<Vec<SessionMeta>> {
    let reply = timeout(
        Duration::from_secs(3),
        client.call("session.list", json!({})),
    )
    .await
    .context("Timed out listing sessions")??;
    Ok(picker_sessions(session_list(&reply)?))
}

fn picker_sessions(mut sessions: Vec<SessionMeta>) -> Vec<SessionMeta> {
    sessions.retain(|meta| {
        meta.policy
            .as_ref()
            .is_none_or(|policy| policy.parent.is_none())
    });
    sessions.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.0.cmp(&b.id.0))
    });

    sessions
}

pub async fn delete_session(id: &SessionId) -> Result<Result<Vec<SessionMeta>>> {
    let mut client = handshake().await?;
    timeout(
        Duration::from_secs(5),
        client.call("session.delete", json!({"session_id":id})),
    )
    .await
    .context("Timed out deleting the session")??;
    Ok(list_sessions(&mut client).await)
}

async fn connect() -> Result<Client> {
    let response = handshake().await;
    if response.as_ref().is_err_and(|error| {
        error
            .downcast_ref::<ConnectionError>()
            .is_some_and(ConnectionError::daemon_missing)
    }) {
        start_daemon()
            .await
            .context(ConnectionError::StartingDaemon)?;
        return handshake().await;
    }
    response
}

async fn handshake() -> Result<Client> {
    timeout(Duration::from_secs(5), Client::handshake())
        .await
        .context("Timed out connecting to paperd")?
}

async fn attach(mut client: Client, id: SessionId) -> Result<(Client, Opened)> {
    if !client.paged {
        let transcript = Transcript::from_attach(client.legacy_attach(id).await?)?;
        return Ok((
            client,
            Opened {
                transcript,
                preferences: HashMap::new(),
                cursor_token: None,
                history_windows: false,
                tasks: Vec::new(),
                schedule_count: 0,
            },
        ));
    }
    let tail = client
        .history_windows
        .then_some(paper_core::rpc::HISTORY_WINDOW);
    let mut baseline = client.baseline(&id, 0, tail, None).await?;
    let transcript = project(&mut client, &mut baseline).await?;
    client.ready(&baseline).await?;
    Ok((
        client,
        Opened {
            transcript,
            preferences: baseline.preferences,
            cursor_token: Some(baseline.cursor_token),
            history_windows: baseline.history_windows,
            tasks: baseline.tasks,
            schedule_count: baseline.schedule_count,
        },
    ))
}

async fn project(client: &mut Client, baseline: &mut Baseline) -> Result<Transcript> {
    let mut transcript = Transcript::starting_at(baseline.session_id.clone(), baseline.after);
    while transcript.sequence < baseline.watermark {
        for record in client.page(baseline, transcript.sequence).await? {
            transcript.apply(&record)?;
        }
    }
    if baseline.history_windows && transcript.before > 0 {
        let [columns, rows] = crate::terminal::Terminal::dimensions()?;
        // A transport page counts events. Multiple pages of deltas may be
        // needed to paint even one screen. Grow backwards only while sparse.
        let mut span = baseline.watermark - baseline.after;
        while transcript.before > 0
            && (needs_reply_prefix(&transcript)
                || !fills_screen(&transcript, columns, rows, &baseline.preferences))
        {
            span = span.saturating_mul(2).max(paper_core::rpc::HISTORY_WINDOW);
            let after = baseline.watermark.saturating_sub(span);
            let (expanded, preferences) = history(
                baseline.session_id.clone(),
                baseline.cursor_token.clone(),
                after,
                baseline.watermark,
                None,
            )
            .await?;
            transcript = expanded;
            baseline.preferences.extend(preferences);
        }
    }
    transcript.status = baseline.status;
    transcript.active = baseline.active_turn_id.clone();
    if let Some(meta) = &baseline.metadata {
        transcript.metadata(meta);
    }
    if baseline.history_windows {
        transcript.question.clone_from(&baseline.question);
    }
    Ok(transcript)
}

// A page of token-sized deltas can start inside a drawing. Measuring
// that suffix as Markdown mistakes the closing fence for an opening one.
// Recover the single reply's prefix before accepting it as the live tail,
// bounding the extra work for very long generations.
fn needs_reply_prefix(transcript: &Transcript) -> bool {
    use paper_ui::sheet::{Block, Content};
    matches!(transcript.blocks(), [Block { content: Content::Markdown(text), .. }]
        if text.len() <= 32 * 1024
            && transcript.sequence.saturating_sub(transcript.before) < 8 * paper_core::rpc::HISTORY_PAGE)
}

fn fills_screen(
    transcript: &Transcript,
    columns: u16,
    rows: u16,
    preferences: &HashMap<String, bool>,
) -> bool {
    use paper_ui::{layout::Geometry, theme::Theme, viewport::Viewport};
    let blocks = transcript.blocks();
    if blocks.len() >= usize::from(rows) {
        return true;
    }
    let mut viewport = Viewport::default();
    for (index, block) in blocks.iter().enumerate() {
        if let Some(collapsed) = preferences.get(&block.id.sequence.to_string()) {
            viewport.set_open(index, blocks, !collapsed);
        }
    }
    let height = f64::from(rows);
    viewport.measure(
        blocks,
        height,
        Geometry {
            width: usize::from(columns),
            cell: [1, 1],
        },
        Theme::LIGHT,
        [],
        |_| None,
    );
    viewport.total() >= height
}

pub async fn activity_start(session: SessionId, token: SessionId, before: u64) -> Result<u64> {
    timeout(Duration::from_secs(8), async {
        let mut client = handshake().await?;
        client.activity_start(&session, &token, before).await
    })
    .await
    .context("Timed out finding activity start")?
}

pub(crate) async fn contents(
    session: SessionId,
    token: SessionId,
    through: u64,
    progress: watch::Sender<u8>,
) -> Result<Vec<crate::toc::Passage>> {
    let local_session = session.clone();
    let local_progress = progress.clone();
    let local = tokio::task::spawn_blocking(move || {
        index_local_contents(local_session, through, &local_progress)
    })
    .await?;
    if let Ok(index) = local {
        return Ok(index);
    }
    timeout(
        Duration::from_secs(20),
        index_remote_contents(session, token, through, &progress),
    )
    .await
    .context("Timed out indexing earlier responses")?
}

fn index_local_contents(
    session: SessionId,
    through: u64,
    progress: &watch::Sender<u8>,
) -> Result<Vec<crate::toc::Passage>> {
    let id = Path::new(&session.0);
    anyhow::ensure!(id.file_name() == Some(id.as_os_str()), "Invalid session ID");
    let path = paper_core::config::Paths::resolve()?
        .state
        .join("sessions")
        .join(id)
        .join("events.jsonl");
    // Open the existing snapshot source read-only without holding the daemon's session lock.
    let mut journal = BufReader::with_capacity(256 * 1024, std::fs::File::open(path)?);
    let mut transcript = Transcript::new(session);
    let mut passages = BTreeMap::new();
    let mut line = Vec::new();
    while transcript.sequence < through {
        anyhow::ensure!(
            journal.read_until(b'\n', &mut line)? > 0,
            "Session journal ended early"
        );
        let mut record: Record = serde_json::from_slice(&line)?;
        line.clear();
        // Keep the passage boundary without retaining reasoning text in the projection.
        if let Event::ReasoningDelta { text } = &mut record.event {
            if !text.is_empty() {
                text.clear();
                text.push(' ');
            }
        }
        record.hide_provider_state();
        anyhow::ensure!(
            record.session_id == transcript.session,
            "Session journal changed"
        );
        transcript.apply(&record)?;
        if transcript.sequence % 4096 == 0 || transcript.sequence == through {
            index_contents_page(&mut passages, &mut transcript, through, progress)?;
        }
    }
    Ok(passages.into_values().collect())
}

async fn index_remote_contents(
    session: SessionId,
    token: SessionId,
    through: u64,
    progress: &watch::Sender<u8>,
) -> Result<Vec<crate::toc::Passage>> {
    let mut client = handshake().await?;
    let mut transcript = Transcript::new(session.clone());
    let mut passages = BTreeMap::new();
    while transcript.sequence < through {
        let after = transcript.sequence;
        let end = through.min(after.saturating_add(paper_core::rpc::HISTORY_PAGE));
        let page = client
            .history_page(&session, &token, after, end, false)
            .await?;
        for record in page.events {
            transcript.apply(&record)?;
        }
        anyhow::ensure!(
            transcript.sequence > after,
            "Response index made no progress"
        );
        index_contents_page(&mut passages, &mut transcript, through, progress)?;
    }
    Ok(passages.into_values().collect())
}

fn index_contents_page(
    passages: &mut BTreeMap<u64, crate::toc::Passage>,
    transcript: &mut Transcript,
    through: u64,
    progress: &watch::Sender<u8>,
) -> Result<()> {
    anyhow::ensure!(!progress.is_closed(), "Contents panel closed");
    crate::toc::Toc::collect(passages, transcript);
    transcript.trim_before(transcript.sequence);
    let percent = (transcript.sequence.saturating_mul(100) / through).min(100) as u8;
    progress.send_if_modified(|previous| {
        if percent > *previous {
            *previous = percent;
            true
        } else {
            false
        }
    });
    Ok(())
}

pub async fn history(
    session: SessionId,
    token: SessionId,
    after: u64,
    through: u64,
    fill_until: Option<u64>,
) -> Result<(Transcript, HashMap<String, bool>)> {
    timeout(
        Duration::from_secs(8),
        read_history(
            Transcript::starting_at(session, after),
            token,
            through,
            fill_until,
        ),
    )
    .await
    .context("Timed out reading session history")?
}

pub(crate) async fn extend_history(
    transcript: Transcript,
    token: SessionId,
    through: u64,
) -> Result<(Transcript, HashMap<String, bool>)> {
    read_history(transcript, token, through, None).await
}

async fn read_history(
    mut transcript: Transcript,
    token: SessionId,
    mut through: u64,
    fill_until: Option<u64>,
) -> Result<(Transcript, HashMap<String, bool>)> {
    let mut client = handshake().await?;
    let session = transcript.session.clone();
    let mut preferences = HashMap::new();
    while transcript.sequence < through {
        let after = transcript.sequence;
        let page_end = through.min(after.saturating_add(paper_core::rpc::HISTORY_PAGE));
        let page = timeout(
            Duration::from_secs(8),
            client.history_page(&session, &token, after, page_end, page_end == through),
        )
        .await
        .context("Timed out reading a session history page")??;
        for record in page.events {
            transcript.apply(&record)?;
        }
        for (first, source, path) in page.images {
            transcript.image_artifact(first, &source, &path);
        }
        preferences.extend(page.preferences);
        if transcript.sequence == through {
            if let Some(end) = fill_until.filter(|&end| end > through) {
                let [cols, rows] = crate::terminal::Terminal::dimensions()?;
                if !fills_screen(&transcript, cols, rows, &preferences) {
                    through = end.min(through.saturating_add(paper_core::rpc::HISTORY_WINDOW));
                }
            }
        }
    }
    Ok((transcript, preferences))
}

async fn list_agents(session: &SessionId, name: &str) -> Result<Value> {
    let mut client = Client::handshake().await?;
    let mut agents = Vec::new();
    let mut after = String::new();
    loop {
        let page = client
            .call(
                "agent.list",
                json!({"session_id":session,"name":name,"after":after,"limit":100}),
            )
            .await?;
        agents.extend(
            page["agents"]
                .as_array()
                .context("Invalid discovery page")?
                .iter()
                .cloned(),
        );
        let Some(next) = page["next"].as_str() else {
            break;
        };
        anyhow::ensure!(next > after.as_str(), "Discovery cursor did not advance");
        after = next.into();
    }
    Ok(json!({"agents":agents}))
}

async fn run(
    mut client: Client,
    mut session: SessionId,
    mut sequence: u64,
    mut cursor_token: Option<SessionId>,
    mut commands: mpsc::Receiver<Command>,
    messages: &mpsc::Sender<Message>,
) -> Result<()> {
    let mut pending = HashMap::new();
    let mut connection_error = None;
    let mut agent_poll = tokio::time::interval(Duration::from_secs(2));
    agent_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut agents = Vec::new();
    loop {
        if let Some(error) = connection_error.take() {
            if !client.paged {
                return Err(error);
            }
            let submission = pending.values().find_map(|op| match op {
                Pending::Prompt(id, _) => Some(id.clone()),
                _ => None,
            });
            client = reconnect(
                &session,
                &mut sequence,
                &mut cursor_token,
                submission,
                &error,
                messages,
            )
            .await?;
            pending.clear();
            agent_poll.reset_immediately();
        }
        let prompt_deadline = client
            .paged
            .then(|| {
                pending.values().find_map(|op| match op {
                    Pending::Prompt(id, deadline) => Some((id.clone(), *deadline)),
                    _ => None,
                })
            })
            .flatten();
        let message = tokio::select! {
            _ = agent_poll.tick(), if client.active_agents => {
                if !pending.values().any(|op| matches!(op, Pending::ActiveAgents)) {
                    match client.start_call("session.active_agents", json!({"session_id":session})).await {
                        Ok(id) => { pending.insert(id, Pending::ActiveAgents); }
                        Err(error) => connection_error = Some(error),
                    }
                }
                continue;
            }
            _ = async {
                match prompt_deadline.as_ref() {
                    Some((_, deadline)) => tokio::time::sleep_until(*deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                let submission = prompt_deadline.map(|(id, _)| id);
                let error = anyhow::anyhow!("Timed out waiting for prompt acknowledgement");
                client = reconnect(&session, &mut sequence, &mut cursor_token, submission, &error, messages).await?;
                pending.clear();
                continue;
            }
            command = commands.recv() => match command {
                Some(Command::Suggest(source)) => {
                    let messages=messages.clone();
                    let session=session.clone();
                    tokio::spawn(async move {
                        let result=timeout(Duration::from_secs(4), suggestions(&session,source)).await.ok().and_then(Result::ok);
                        let _=messages.send(Message::Suggestions(session,source,result)).await;
                    });
                    continue;
                }
                Some(Command::Prompt { text, submission }) => {
                    let result = timeout(Duration::from_secs(3), client.start_call("session.prompt", json!({
                        "session_id":session,"text":text,"submission_id":submission,"queue_if_busy":true,
                    }))).await;
                    match result {
                        Ok(Ok(id)) => {
                            pending.insert(id, Pending::Prompt(submission, tokio::time::Instant::now() + Duration::from_secs(3)));
                            continue;
                        }
                        other => {
                            let error = match other {
                                Ok(Err(error)) => error,
                                Err(error) => error.into(),
                                _ => unreachable!(),
                            };
                            if !client.paged { return Err(error); }
                            client = reconnect(&session, &mut sequence, &mut cursor_token, Some(submission), &error, messages).await?;
                            pending.clear();
                            continue;
                        }
                    }
                }
                Some(Command::Operation { method: "account.status", args })
                    if args["route"]["provider"] != "openai" => {
                    if client.account_status {
                        let messages = messages.clone();
                        tokio::spawn(async move {
                            // Poll the provider without blocking session requests and live events.
                            let result = timeout(Duration::from_secs(8), async {
                                let mut client = Client::handshake().await?;
                                client.call("account.status", args).await
                            }).await.unwrap_or_else(|error| Err(error.into()));
                            let _ = messages.send(Message::Operation("account.status", result)).await;
                        });
                    }
                    continue;
                }
                Some(command @ (Command::Operation { .. } | Command::Cancel(_))) => {
                    let (method, args, request) = match command {
                        Command::Operation { method: "account.status", .. }
                            if !client.account_status => continue,
                        Command::Operation { method, mut args } => {
                            args["session_id"] = json!(session);
                            let rpc_method = if method == "overview.schedules" { "schedule.list" } else { method };
                            (rpc_method, args, Pending::Operation(method))
                        }
                        Command::Cancel(turn) => ("session.cancel", json!({"session_id":session,"turn_id":turn}), Pending::Cancel),
                        _ => unreachable!(),
                    };
                    match client.start_call(method, args).await {
                        Ok(id) => { pending.insert(id, request); }
                        Err(error) => { connection_error = Some(error); }
                    }
                    continue;
                }
                Some(Command::Agents(name)) => {
                    let result = timeout(Duration::from_secs(5), list_agents(&session,&name))
                        .await.unwrap_or_else(|error|Err(error.into()));
                    Message::Operation("agent.list",result)
                }
                Some(Command::List) => {
                    let list = timeout(Duration::from_secs(3), async {
                        let mut listing = Client::handshake().await?;
                        list_sessions(&mut listing).await
                    }).await.unwrap_or_else(|error| Err(error.into()));
                    Message::List(list)
                }
                Some(operation @ (Command::New(_) | Command::Fork(_) | Command::Resume(_))) => {
                    let created = matches!(operation, Command::New(_) | Command::Fork(_));
                    let result = match operation {
                        Command::Fork(name) => fork(&session, sequence, name).await,
                        Command::New(selection) => open(None, false, &selection).await,
                        Command::Resume(name) => open(Some(&name), true, &Selection::default()).await,
                        _ => unreachable!(),
                    };
                    let opened = match result {
                        Ok((next, opened)) => {
                            client = next;
                            session = opened.transcript.session.clone();
                            sequence = opened.transcript.sequence;
                            cursor_token.clone_from(&opened.cursor_token);
                            pending.clear();
                            agents.clear();
                            agent_poll.reset_immediately();
                            Ok(opened)
                        }
                        Err(error) => Err(error),
                    };
                    Message::Open { result: opened, created }
                }
                None => return Ok(()),
            },
            received = client.next() => {
                let frame = match received {
                    Ok(frame) => frame,
                    Err(error) => {
                        connection_error = Some(error);
                        continue;
                    }
                };
                if frame["method"] == "connection.heartbeat" {
                    continue;
                }
                if frame["method"].is_string() {
                    if frame["method"] == "connection.error" || (frame["method"] == "session.error" && frame["params"]["session_id"] == session.0) {
                        let params = &frame["params"];
                        connection_error = rpc_failure::<()>(params.get("error").unwrap_or(params)).err();
                        continue;
                    }
                    if frame["method"] == "session.event" && frame["params"]["session_id"] == session.0 {
                        let last = frame["params"]["seq"].as_u64().context("Missing event sequence")?;
                        if last != sequence + 1 {
                            connection_error = Some(anyhow::anyhow!("Session event sequence gap"));
                            continue;
                        }
                        sequence = last;
                    }
                    Message::Notice(frame)
                } else {
                    let id = frame["id"].as_u64().context("Unexpected daemon response ID")?;
                    let operation = pending.remove(&id).context("Unexpected daemon response ID")?;
                    let result = frame.get("error").map_or_else(
                        || frame.get("result").context("RPC response missing result"),
                        rpc_failure,
                    );
                    match operation {
                        Pending::Prompt(..) => Message::Prompt(result.and_then(PromptReceipt::parse)),
                        Pending::Cancel => Message::Cancel(result.and_then(|value| {
                            value["cancelled"].as_bool().context("Missing cancellation result")
                        })),
                        Pending::ActiveAgents => {
                            let Ok(value) = result else { continue };
                            let Ok(next) = serde_json::from_value::<Vec<String>>(value["agents"].clone()) else { continue };
                            if agents == next { continue; }
                            agents = next;
                            Message::ActiveAgents(agents.clone())
                        }
                        Pending::Operation(method) => Message::Operation(method, result.cloned()),
                    }
                }
            }
        };
        if messages.send(message).await.is_err() {
            return Ok(());
        }
    }
}

async fn reconnect(
    session: &SessionId,
    sequence: &mut u64,
    cursor_token: &mut Option<SessionId>,
    submission: Option<SessionId>,
    error: &anyhow::Error,
    messages: &mpsc::Sender<Message>,
) -> Result<Client> {
    messages
        .send(Message::Reconnecting(error.to_string()))
        .await?;
    loop {
        let connected = timeout(Duration::from_secs(2), async {
            let mut client = Client::handshake().await?;
            let tail = client
                .history_windows
                .then_some(paper_core::rpc::HISTORY_WINDOW);
            let baseline = client
                .baseline(session, *sequence, tail, cursor_token.as_ref())
                .await?;
            Ok::<_, anyhow::Error>((client, baseline))
        })
        .await;
        if let Ok(Ok((mut client, mut baseline))) = connected {
            let result = async {
                let reset = if baseline.reset || baseline.after != *sequence {
                    Some(project(&mut client, &mut baseline).await?)
                } else {
                    while *sequence < baseline.watermark {
                        for record in client.page(&baseline, *sequence).await? {
                            let seq = record.seq;
                            send_record(messages, record).await?;
                            *sequence = seq;
                        }
                    }
                    None
                };
                client.ready(&baseline).await?;
                let accepted = if let Some(submission) = &submission {
                    let result = client
                        .call(
                            "session.submission",
                            json!({
                                "session_id":session,"submission_id":submission
                            }),
                        )
                        .await?;
                    Some(PromptReceipt::parse(&result).map(|receipt| match receipt {
                        PromptReceipt::Started(id)
                            if baseline.active_turn_id.as_ref() != Some(&id) =>
                        {
                            PromptReceipt::Finished
                        }
                        receipt => receipt,
                    }))
                } else {
                    None
                };
                if let Some(transcript) = reset {
                    messages.send(Message::Reset(transcript)).await?;
                    *sequence = baseline.watermark;
                }
                *cursor_token = Some(baseline.cursor_token.clone());
                messages.send(Message::Reconnected(baseline)).await?;
                if let Some(accepted) = accepted {
                    messages.send(Message::Prompt(accepted)).await?;
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if result.is_ok() {
                return Ok(client);
            }
        }
        if messages.is_closed() {
            anyhow::bail!("Sheet closed");
        }
        sleep(Duration::from_millis(300)).await;
    }
}

async fn send_record(messages: &mpsc::Sender<Message>, record: Record) -> Result<()> {
    messages
        .send(Message::Notice(paper_core::rpc::notification(
            "session.event",
            json!(record),
        )))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawing_suffix_needs_earlier_history_even_if_it_fills_the_screen() {
        let session = SessionId("ses_fixture".into());
        let mut transcript = Transcript::starting_at(session.clone(), 100);
        let mut append = |text: String| {
            let record = Record {
                v: 1,
                session_id: session.clone(),
                seq: transcript.sequence + 1,
                at: "2026-11-28T12:00:00Z".parse().unwrap(),
                turn_id: None,
                event: Event::TextDelta { text },
            };
            transcript.apply(&record).unwrap();
            needs_reply_prefix(&transcript)
        };
        assert!(append(format!(
            "CPU ---> RAM\n```\n{}",
            "row\n".repeat(100)
        )));
        assert!(!append("x".repeat(32 * 1024)));
    }

    #[test]
    fn pickers_sort_all_top_level_sessions_including_independent_forks() {
        let session = |id, updated_at, policy| {
            serde_json::from_value::<SessionMeta>(json!({
                "id": id, "name": id, "cwd": "/", "model": "test", "provider": "test",
                "status":"idle", "archived":false, "created_at":"2026-01-01T00:00:00Z",
                "updated_at": updated_at, "policy":policy
            }))
            .unwrap()
        };
        let sessions = vec![
            session(
                "child",
                "2026-01-03T00:00:00Z",
                json!({"parent":"root","siblings":false,"tools":[]}),
            ),
            session("root", "2026-01-01T00:00:00Z", Value::Null),
            session(
                "fork",
                "2026-01-02T00:00:00Z",
                json!({"parent":null,"siblings":false,"tools":[]}),
            ),
        ];
        let visible = picker_sessions(sessions);
        assert_eq!(
            visible
                .iter()
                .map(|meta| meta.id.0.as_str())
                .collect::<Vec<_>>(),
            ["fork", "root"]
        );
    }
}
