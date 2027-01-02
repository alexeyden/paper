use crate::{
    redact::Redactor,
    session::{
        storage_error, Command, MissingCredential, Reply, Session, SessionEntry, SessionRegistry,
        Settings, Subscriber,
    },
    storage::Stored,
};
use anyhow::{ensure, Context, Result};
use paper_core::route::{AuthMode, ProviderId, Route, Selection, TaskClass};
use paper_core::{
    config::{Config, ConfigKey, ContextLimits},
    ids::{SessionId, TurnId},
    rpc::{self, Request, RpcError, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, PROTOCOL_VERSION},
};
use paper_providers::Provider;
use paper_session::Catalog;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot, Notify},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub struct Server {
    listener: UnixListener,
    socket: Socket,
    state: Arc<State>,
}

struct Socket {
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for Socket {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) struct State {
    pub(crate) monitors: crate::monitor::Monitors,
    sessions: Arc<SessionRegistry>,
    pub(super) state_dir: PathBuf,
    catalog: Arc<Mutex<Catalog>>,
    damaged: HashMap<SessionId, String>,
    stop: CancellationToken,
    selection: Selection,
    settings: Settings,
    config: Mutex<Option<PathBuf>>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
}

impl Server {
    pub fn bind(
        socket: &Path,
        state_dir: PathBuf,
        model: String,
        provider: Arc<dyn Provider>,
        max_steps: usize,
        secrets: Vec<String>,
    ) -> Result<Self> {
        Self::bind_with_context(
            socket,
            state_dir,
            model,
            provider,
            max_steps,
            secrets,
            ContextLimits::default(),
        )
    }

    pub fn bind_with_context(
        socket: &Path,
        state_dir: PathBuf,
        model: String,
        provider: Arc<dyn Provider>,
        max_steps: usize,
        secrets: Vec<String>,
        context: ContextLimits,
    ) -> Result<Self> {
        Self::bind_with_routes(
            socket,
            state_dir,
            Selection {
                model,
                route: Route::default(),
            },
            HashMap::from([(ProviderId::Deepseek, provider)]),
            max_steps,
            secrets,
            context,
        )
    }

    pub fn bind_with_routes(
        socket: &Path,
        state_dir: PathBuf,
        selection: Selection,
        providers: HashMap<ProviderId, Arc<dyn Provider>>,
        max_steps: usize,
        secrets: Vec<String>,
        context: ContextLimits,
    ) -> Result<Self> {
        context.validate()?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&state_dir)?;
        if let Some(parent) = state_dir
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            File::open(parent)?.sync_all()?;
        }
        let ownership = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(state_dir.join("paperd.lock"))?;
        // SAFETY: ownership is an open file and remains held for the server lifetime.
        if unsafe { libc::flock(ownership.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error()).context(
                "paperd address already in use: another daemon owns this state directory",
            );
        }
        let parent = socket
            .parent()
            .context("socket requires an owner-only parent directory")?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let metadata = fs::symlink_metadata(parent)?;
        // SAFETY: geteuid takes no arguments and returns this process's effective UID.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0,
            "socket directory must be owned by the daemon user with owner-only permissions: {}",
            parent.display()
        );
        if let Ok(meta) = fs::symlink_metadata(socket) {
            ensure!(
                meta.file_type().is_socket() && meta.uid() == uid,
                "Socket path is already in use"
            );
            match std::os::unix::net::UnixStream::connect(socket) {
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    let current = fs::symlink_metadata(socket)?;
                    ensure!(
                        (current.dev(), current.ino()) == (meta.dev(), meta.ino()),
                        "Socket owner changed"
                    );
                    fs::remove_file(socket)?;
                }
                _ => anyhow::bail!("paperd socket address already in use: {}", socket.display()),
            }
        }
        let listener =
            UnixListener::bind(socket).with_context(|| format!("bind {}", socket.display()))?;
        let meta = fs::symlink_metadata(socket)?;
        let guard = Socket {
            path: socket.to_owned(),
            identity: (meta.dev(), meta.ino()),
        };
        ensure!(
            meta.file_type().is_socket(),
            "bound path is not a Unix socket"
        );
        fs::set_permissions(socket, Permissions::from_mode(0o600))?;
        // Shells inherit only PATH from the daemon. The configured API key
        // can itself come from PATH, so exclude any value containing a secret.
        let shell_path = std::env::var_os("PATH").filter(|path| {
            !secrets
                .iter()
                .filter(|secret| !secret.is_empty())
                .any(|secret| {
                    path.as_encoded_bytes()
                        .windows(secret.len())
                        .any(|part| part == secret.as_bytes())
                })
        });
        let mut catalog = Catalog::open(&state_dir)?;
        reap_deleted_sessions(&state_dir, &mut catalog)?;
        let damaged = discover(&state_dir, &mut catalog)?;
        Ok(Self {
            listener,
            socket: guard,
            state: Arc::new(State {
                sessions: Arc::default(),
                monitors: crate::monitor::Monitors::default(),
                state_dir,
                catalog: Arc::new(Mutex::new(catalog)),
                damaged,
                stop: CancellationToken::new(),
                selection,
                settings: Settings {
                    providers,
                    auth: None,
                    provider_configs: Arc::default(),
                    pricing: Arc::default(),
                    task_routes: HashMap::new(),
                    presets: Arc::default(),
                    agents: paper_core::config::AgentsConfig::default(),
                    child_route: None,
                    limits: paper_core::config::LimitsConfig::default(),
                    plan_turns: Arc::new(tokio::sync::Semaphore::new(
                        paper_core::config::AgentsConfig::default().max_concurrent_plan_turns,
                    )),
                    web: paper_tools::WebTools::new(None)?,
                    clock: Arc::new(chrono::Utc::now),
                    dispatch: Arc::new(Notify::new()),
                    state_lock: Arc::new(ownership),
                    max_steps,
                    context,
                    shell_path,
                    skill_paths: crate::workspace::SkillPaths::default(),
                    project_memory_auto_save: true,
                    redactor: Arc::new(Redactor::new(secrets)),
                },
                config: Mutex::new(None),
                shutdown: CancellationToken::new(),
                tasks: TaskTracker::new(),
            }),
        })
    }

    pub fn with_web_tools(mut self, web: paper_tools::WebTools) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("server has not started")
            .settings
            .web = web;
        self
    }

    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        let state = Arc::get_mut(&mut self.state).expect("server has not started");
        state.settings.skill_paths = crate::workspace::SkillPaths::for_config(&path);
        state.config = Mutex::new(Some(path));
        self
    }

    pub fn with_project_memory_auto_save(mut self, enabled: bool) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("server has not started")
            .settings
            .project_memory_auto_save = enabled;
        self
    }

    pub fn with_credentials(
        mut self,
        file: PathBuf,
        configs: paper_core::config::Providers,
    ) -> Result<Self> {
        let settings = &mut Arc::get_mut(&mut self.state)
            .expect("server has not started")
            .settings;
        settings.auth = Some(Arc::new(crate::auth::Auth::load(
            file,
            settings.redactor.clone(),
        )?));
        settings.provider_configs = Arc::new(configs);
        Ok(self)
    }

    pub fn with_pricing(
        mut self,
        pricing: HashMap<String, paper_core::config::ModelPrice>,
    ) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("server has not started")
            .settings
            .pricing = Arc::new(pricing);
        self
    }

    pub fn with_presets(
        mut self,
        presets: std::collections::BTreeMap<String, paper_core::preset::PresetConfig>,
    ) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("server has not started")
            .settings
            .presets = Arc::new(presets);
        self
    }

    pub fn with_task_routes(mut self, routes: HashMap<TaskClass, Selection>) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("server has not started")
            .settings
            .task_routes = routes;
        self
    }

    pub fn with_agents(
        mut self,
        agents: paper_core::config::AgentsConfig,
        child_route: Option<Selection>,
    ) -> Self {
        let settings = &mut Arc::get_mut(&mut self.state)
            .expect("server has not started")
            .settings;
        settings.plan_turns = Arc::new(tokio::sync::Semaphore::new(
            agents.max_concurrent_plan_turns.max(1),
        ));
        settings.agents = agents;
        settings.child_route = child_route;
        self
    }

    pub fn with_limits(mut self, limits: paper_core::config::LimitsConfig) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("server has not started")
            .settings
            .limits = limits;
        self
    }

    pub fn with_clock(
        mut self,
        clock: impl Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync + 'static,
    ) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("server has not started")
            .settings
            .clock = Arc::new(clock);
        self
    }

    pub async fn serve(self, stop: CancellationToken) -> Result<()> {
        let state = self.state.clone();
        let startup_spawns = state.catalog.lock().expect("catalog").pending_spawns()?;
        for spawn in startup_spawns {
            if let Err(error) = state.initialize_child(&spawn) {
                state
                    .catalog
                    .lock()
                    .expect("catalog")
                    .fail_spawn(&spawn.child, &error.message)?;
            }
        }
        let startup = (state.settings.clock)();
        state
            .catalog
            .lock()
            .expect("catalog")
            .expire_claims(startup)?;
        state
            .catalog
            .lock()
            .expect("catalog")
            .mark_startup_overdue(startup)
            .context("Mark overdue schedules at startup")?;
        self.state.tasks.spawn(async move {
            state.dispatch_inputs().await;
        });
        let mut next_id = 0;
        let result = loop {
            let stream = tokio::select! {
                biased;
                _ = stop.cancelled() => break Ok(()),
                _ = self.state.stop.cancelled() => break Ok(()),
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => break Err(error.into()),
                },
            };
            // SAFETY: geteuid is a side-effect-free process credential query.
            if !stream
                .peer_cred()
                .is_ok_and(|credential| credential.uid() == unsafe { libc::geteuid() })
            {
                continue;
            }
            next_id += 1;
            let state = self.state.clone();
            self.state.tasks.spawn(connection(stream, state, next_id));
        };
        drop(self.listener);
        self.state.monitors.shutdown().await;
        self.state.shutdown.cancel();
        self.state.tasks.close();
        self.state.tasks.wait().await;
        drop(self.socket);
        // Release ownership before returning, even if a concurrent fork still
        // holds a copy of the close-on-exec descriptor.
        // SAFETY: the descriptor is open and all tracked writers have stopped.
        let unlocked =
            unsafe { libc::flock(self.state.settings.state_lock.as_raw_fd(), libc::LOCK_UN) };
        if unlocked != 0 {
            return result.and_then(|()| {
                Err(io::Error::last_os_error()).context("Release paperd state lock")
            });
        }
        result
    }
}

pub(crate) const DELETED_SESSIONS: &str = "deleted-sessions";

fn reap_deleted_sessions(root: &Path, catalog: &mut Catalog) -> Result<()> {
    let trash = root.join(DELETED_SESSIONS);
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&trash)?;
    File::open(root)?.sync_all()?;
    for entry in fs::read_dir(trash)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            let id = SessionId(entry.file_name().to_string_lossy().into_owned());
            catalog.delete_session(&id)?;
            remove_deleted_session(&entry.path());
        }
    }
    Ok(())
}

pub(crate) fn remove_deleted_session(path: &Path) {
    if let Err(error) = fs::remove_dir_all(path) {
        eprintln!(
            "paperd: could not clean up deleted session {}: {error}",
            path.display()
        );
    }
}

fn discover(root: &Path, catalog: &mut Catalog) -> Result<HashMap<SessionId, String>> {
    let mut stale: HashSet<_> = catalog.session_ids()?.into_iter().collect();
    let sessions = root.join("sessions");
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&sessions)?;
    let mut damaged = HashMap::new();
    for directory in fs::read_dir(sessions)? {
        let directory = directory?;
        if !directory.file_type()?.is_dir() {
            continue;
        }
        let id = SessionId(directory.file_name().to_string_lossy().into_owned());
        stale.remove(&id);
        let result = (|| {
            let index = match catalog.indexed(&id) {
                Ok(index) => index,
                Err(error) => {
                    eprintln!("paperd: rebuilding catalog entry for {}: {error}", id.0);
                    None
                }
            };
            let mut stored = Stored::load(root, id.clone(), index)?;
            stored.recover(
                "The daemon stopped before recording a terminal outcome.",
                true,
            )?;
            stored.interrupt_monitors()?;
            if let Some(input) = catalog.queued_head(&id).map_err(io::Error::other)? {
                if let Some(turn) = stored.submission(&input.id.0)? {
                    catalog
                        .acknowledge_input(&input, Some(&turn))
                        .map_err(io::Error::other)?;
                }
            }
            stored.write_memory()?;
            stored.index(catalog)
        })();
        if let Err(error) = result {
            let message = format!("{}: {error}", id.0);
            eprintln!("paperd: {message}");
            catalog.remove_projection(&id)?;
            damaged.insert(id, message);
        }
    }
    for id in stale {
        catalog.remove_projection(&id)?;
    }
    Ok(damaged)
}

#[derive(PartialEq, Eq)]
enum Handshake {
    New,
    AwaitingInitialized,
    Ready,
}

struct Connection {
    id: u64,
    events: mpsc::Sender<Value>,
    disconnected: CancellationToken,
    attached: HashMap<String, Attachment>,
    handshake: Handshake,
    wake: Arc<Notify>,
    generation: u64,
    stop_after_reply: bool,
}

struct Attachment {
    sender: mpsc::Sender<Command>,
    watermark: u64,
    cursor: u64,
    generation: Option<u64>,
    ready: bool,
}

async fn connection(stream: UnixStream, state: Arc<State>, id: u64) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut pending = Vec::new();
    let (events, mut notifications) = mpsc::channel(128);
    let mut conn = Connection {
        id,
        events,
        disconnected: CancellationToken::new(),
        attached: HashMap::new(),
        handshake: Handshake::New,
        wake: Arc::new(Notify::new()),
        generation: 0,
        stop_after_reply: false,
    };
    let wake = conn.wake.clone();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat.tick().await;
    loop {
        let message = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => break,
            _ = conn.disconnected.cancelled() => {
                let _ = write(&mut writer, &rpc::notification("connection.error",
                    json!(RpcError::new(-32006, "Subscriber fell behind")))).await;
                break;
            }
            frame = rpc::read_frame(&mut reader, &mut pending, MAX_REQUEST_BYTES) => {
                match frame {
                    Ok(Some(frame)) => match conn.request(&state, &frame).await {
                        Some(message) => message,
                        None => continue,
                    },
                    Ok(None) => break,
                    Err(_) => {
                        let _ = write(&mut writer, &rpc::response(Value::Null, Err(RpcError::new(-32700, "Invalid or oversized RPC frame")))).await;
                        break;
                    }
                }
            }
            _ = wake.notified() => match conn.live_batch().await {
                Some(message) => message,
                None => continue,
            },
            _ = heartbeat.tick() => rpc::notification("connection.heartbeat", json!({})),
            event = notifications.recv() => match event {
                Some(message) if conn.is_after_snapshot(&message) => message,
                Some(_) => continue,
                None => break,
            },
        };
        let sent = write(&mut writer, &message).await;
        if conn.stop_after_reply {
            state.stop.cancel();
        }
        if sent.is_err() {
            break;
        }
    }
    conn.disconnected.cancel();
    drop(notifications);
    for attachment in conn.attached.values() {
        let _ = attachment.sender.try_send(Command::Detach(id));
    }
}

async fn write(writer: &mut (impl AsyncWrite + Unpin), value: &Value) -> io::Result<()> {
    let mut frame = serde_json::to_vec(value)?;
    if frame.len() >= MAX_RESPONSE_BYTES {
        return Err(io::Error::other("RPC response exceeds frame limit"));
    }
    frame.push(b'\n');
    tokio::time::timeout(Duration::from_secs(2), writer.write_all(&frame))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "RPC write timed out"))?
}

impl Connection {
    fn is_after_snapshot(&self, notification: &Value) -> bool {
        let params = &notification["params"];
        params["session_id"]
            .as_str()
            .and_then(|id| self.attached.get(id))
            .is_some_and(|attachment| {
                attachment.generation.is_none()
                    && params["seq"]
                        .as_u64()
                        .is_none_or(|seq| seq > attachment.watermark)
            })
    }

    async fn live_batch(&mut self) -> Option<Value> {
        for (id, attachment) in &mut self.attached {
            let Some(generation) = attachment.generation.filter(|_| attachment.ready) else {
                continue;
            };
            let cursor = attachment.cursor;
            match forward(&attachment.sender, |reply| Command::Page {
                after: cursor,
                through: None,
                reply,
            })
            .await
            {
                Ok(page) if page["through"].as_u64().is_some_and(|seq| seq > cursor) => {
                    attachment.cursor = page["through"].as_u64().expect("page cursor");
                    self.wake.notify_one();
                    return Some(rpc::notification(
                        "session.events",
                        json!({
                            "session_id": id, "generation": generation,
                            "from": cursor + 1, "through": attachment.cursor, "events": page["events"],
                        }),
                    ));
                }
                Ok(_) => {}
                Err(error) => {
                    attachment.ready = false;
                    return Some(rpc::notification(
                        "session.error",
                        json!({"session_id": id, "error": error}),
                    ));
                }
            }
        }
        None
    }

    async fn request(&mut self, state: &Arc<State>, frame: &[u8]) -> Option<Value> {
        let body: Value = match serde_json::from_slice(frame) {
            Ok(value) => value,
            Err(_) => {
                return Some(rpc::response(
                    Value::Null,
                    Err(RpcError::new(-32700, "Invalid JSON")),
                ))
            }
        };
        let request: Request = match serde_json::from_value(body.clone()) {
            Ok(req) if valid_request(&req) => req,
            _ => {
                return Some(rpc::response(
                    Value::Null,
                    Err(RpcError::new(-32600, "Invalid JSON-RPC request")),
                ))
            }
        };
        let id = body.get("id").cloned();
        if request.method != "agent.send" && frame.len() > 1024 * 1024 {
            return id.map(|id| {
                rpc::response(
                    id,
                    Err(RpcError::new(-32602, "RPC request exceeds frame limit")),
                )
            });
        }
        if id.is_none() && request.method != "initialized" {
            return None;
        }
        let result = self.dispatch(state, request, id.is_some()).await;
        id.map(|id| rpc::response(id, result))
    }

    async fn dispatch(
        &mut self,
        state: &Arc<State>,
        request: Request,
        has_id: bool,
    ) -> Result<Value, RpcError> {
        match request.method.as_str() {
            "initialize" if self.handshake == Handshake::New => {
                let params: Initialize = params(request.params)?;
                if params.client_info.name.is_empty()
                    || params.client_info.version.is_empty()
                    || params.protocol_version != PROTOCOL_VERSION
                {
                    return Err(RpcError::new(
                        -32602,
                        "Unsupported protocol version or missing client identity",
                    ));
                }
                self.handshake = Handshake::AwaitingInitialized;
                return Ok(
                    json!({"serverInfo":{"name":"paperd","version":env!("CARGO_PKG_VERSION")},"protocolVersion":PROTOCOL_VERSION,"attachFormats":[1],"historyWindows":true,"accountStatus":true,"modelPresets":true,"activeAgents":true}),
                );
            }
            "initialized" if self.handshake == Handshake::AwaitingInitialized && !has_id => {
                self.handshake = Handshake::Ready;
                return Ok(Value::Null);
            }
            _ if self.handshake != Handshake::Ready => {
                return Err(RpcError::new(
                    -32000,
                    "Complete the initialize handshake first",
                ))
            }
            _ => {}
        }
        match request.method.as_str() {
            "daemon.status" | "auth.status" => {
                let configured = |provider| {
                    state
                        .settings
                        .provider(&Route {
                            provider,
                            ..Route::default()
                        })
                        .is_ok()
                };
                Ok(json!({
                    "pid": std::process::id(),
                    "version": env!("CARGO_PKG_VERSION"),
                    "protocol_version": PROTOCOL_VERSION,
                    "state_path": state.state_dir,
                    "default_selection": state.selection,
                    "providers": [
                        {"id": "deepseek", "auth": AuthMode::ApiKey, "configured": configured(ProviderId::Deepseek)},
                        {"id": "openai", "auth": AuthMode::ApiKey, "configured": configured(ProviderId::Openai)},
                        {"id": "local", "auth": AuthMode::ApiKey, "configured": configured(ProviderId::Local)},
                        {"id": "kimi", "auth": AuthMode::ApiKey, "configured": configured(ProviderId::Kimi)},
                    ],
                    "chatgpt": state.settings.auth.as_ref().map(|auth| auth.status()),
                }))
            }
            "config.get" | "config.set" => {
                #[derive(Deserialize)]
                struct ConfigRequest {
                    key: String,
                    value: Option<Value>,
                }
                let ConfigRequest { key, value } = params(request.params)?;
                let setting = ConfigKey::parse(&key).map_err(selection_error)?;
                // Serialize the entire read, validation and atomic write with other clients.
                let path = state.config.lock().expect("config");
                let path = path
                    .as_ref()
                    .ok_or_else(|| RpcError::new(-32008, "Configuration is unavailable"))?;
                let value = if request.method == "config.set" {
                    let value =
                        value.ok_or_else(|| RpcError::new(-32602, "Provide a config value"))?;
                    setting.write(path, &value).map_err(selection_error)?
                } else {
                    setting.value(&Config::load(path).map_err(selection_error)?)
                };
                Ok(json!({"key":key,"value":value,"takes_effect":setting.takes_effect()}))
            }
            "auth.redirect" => {
                #[derive(Deserialize)]
                struct RedirectRequest {
                    flow_id: String,
                    redirect_url: String,
                }
                let RedirectRequest {
                    flow_id,
                    redirect_url,
                } = params(request.params)?;
                let auth =
                    state.settings.auth.as_ref().ok_or_else(|| {
                        RpcError::new(-32008, "Credential updates are unavailable")
                    })?;
                auth.submit_redirect(&flow_id, &redirect_url)
                    .map_err(selection_error)?;
                Ok(json!({"accepted":true}))
            }
            "auth.login" | "auth.logout" | "auth.cancel" => {
                #[derive(Deserialize)]
                struct AuthRequest {
                    provider: String,
                    mode: AuthMode,
                    account: Option<String>,
                    key: Option<String>,
                    owner: Option<String>,
                }
                let AuthRequest {
                    provider,
                    mode,
                    account,
                    key,
                    owner,
                } = params(request.params)?;
                if owner
                    .as_deref()
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_err())
                {
                    return Err(RpcError::new(-32602, "Invalid sign-in owner"));
                }
                let provider = ProviderId::parse(&provider).map_err(selection_error)?;
                let auth =
                    state.settings.auth.as_ref().ok_or_else(|| {
                        RpcError::new(-32008, "Credential updates are unavailable")
                    })?;
                let result = match (request.method.as_str(), mode, provider) {
                    ("auth.login", AuthMode::ApiKey, _) => {
                        let key = key.ok_or_else(|| RpcError::new(-32602, "Provide an API key"))?;
                        auth.set_key(provider, Some(key)).map(|()| json!({"configured":true}))
                    }
                    ("auth.logout", AuthMode::ApiKey, _) => auth.set_key(provider, None)
                        .map(|()| json!({"removed_saved_key":true,"environment_key_configured":state.settings.providers.contains_key(&provider)})),
                    ("auth.login", AuthMode::ChatgptPlan, ProviderId::Openai) => auth.begin(account.as_deref(), owner).await,
                    ("auth.logout", AuthMode::ChatgptPlan, ProviderId::Openai) => auth.logout(account.as_deref()).await,
                    ("auth.cancel", AuthMode::ChatgptPlan, ProviderId::Openai) => {
                        Ok(json!({"cancelled":auth.cancel(owner.as_deref())}))
                    }
                    _ => Err(anyhow::anyhow!("Unsupported authentication operation")),
                };
                result.map_err(selection_error)
            }
            "model.list" => {
                #[derive(Deserialize)]
                struct CatalogRequest {
                    route: Option<Route>,
                    pinned_account: Option<String>,
                }
                let CatalogRequest {
                    route,
                    pinned_account,
                } = params(if request.params.is_null() {
                    json!({})
                } else {
                    request.params
                })?;
                let scoped = route.is_some();
                let mut routes = vec![
                    Route::default(),
                    Route {
                        provider: ProviderId::Openai,
                        ..Route::default()
                    },
                    Route {
                        provider: ProviderId::Local,
                        ..Route::default()
                    },
                    Route {
                        provider: ProviderId::Kimi,
                        ..Route::default()
                    },
                ];
                if let Some(account) = state.settings.auth.as_ref().and_then(|auth| auth.active()) {
                    routes.push(Route {
                        provider: ProviderId::Openai,
                        auth: AuthMode::ChatgptPlan,
                        account: Some(account),
                    });
                }
                if let Some(route) = route {
                    routes = vec![route];
                }
                let catalogs =
                    futures_util::future::join_all(routes.into_iter().map(|route| async move {
                        let Ok(adapter) = state.settings.provider(&route) else {
                            return (Vec::new(), None);
                        };
                        let provider = route.provider;
                        let base = Selection {
                            route,
                            model: String::new(),
                        };
                        match adapter.models().await {
                            Ok(models) => (
                                models
                                    .into_iter()
                                    .filter_map(|model| {
                                        // Local catalogs use raw IDs such as org/model.
                                        let model = if provider == ProviderId::Local {
                                            format!("local/{model}")
                                        } else {
                                            model
                                        };
                                        Selection::resolve(
                                            &base,
                                            Some(provider.name()),
                                            Some(&model),
                                        )
                                        .ok()
                                    })
                                    .filter(|selection| {
                                        state.settings.redactor.text(&selection.model)
                                            == selection.model
                                    })
                                    .collect(),
                                None,
                            ),
                            Err(error) => {
                                (Vec::new(), Some(format!("{}: {error}", provider.name())))
                            }
                        }
                    }))
                    .await;
                let mut models = Vec::new();
                let mut errors = Vec::new();
                for (entries, error) in catalogs {
                    models.extend(entries);
                    errors.extend(error);
                }
                if !scoped {
                    if let Ok(selection) =
                        state
                            .settings
                            .select(&state.selection, None, None, None, None, None)
                    {
                        models.push(selection);
                    }
                }
                models.sort_by(|left, right| {
                    left.model
                        .cmp(&right.model)
                        .then_with(|| left.route.auth.label().cmp(right.route.auth.label()))
                });
                models.dedup();
                let mut catalog = json!({"models":models,"errors":errors});
                if let Some(id) = pinned_account {
                    if state
                        .settings
                        .auth
                        .as_ref()
                        .is_some_and(|auth| !auth.available(&id))
                    {
                        catalog["unavailable_account"] = json!(id);
                    }
                }
                Ok(catalog)
            }
            "daemon.stop" => {
                self.stop_after_reply = true;
                Ok(json!({"stopping": true}))
            }
            "account.status" => {
                #[derive(Deserialize)]
                struct AccountStatusRequest {
                    route: Route,
                }
                let AccountStatusRequest { route } = params(request.params)?;
                let (windows, balances) = match route.provider {
                    ProviderId::Openai if route.is_plan() => {
                        let account = route.quota_account();
                        let catalog = state.catalog.lock().expect("catalog");
                        let mut windows: Vec<_> = catalog
                            .quota_short_window(&account)
                            .map_err(storage_error)?
                            .into_iter()
                            .collect();
                        if let Some(quota) = catalog.quota_state(&account).map_err(storage_error)? {
                            let label = match quota.window_minutes {
                                Some(300) => Some("5h"),
                                Some(10_080) => Some("7d"),
                                _ => None,
                            };
                            if let Some((label, used_percent)) = label.zip(quota.used_percent) {
                                windows.retain(|window| window.label != label);
                                windows.push(paper_core::event::QuotaWindow {
                                    label: label.into(),
                                    used_percent,
                                    resets_at: quota.resets_at,
                                });
                            }
                        }
                        (windows, Vec::new())
                    }
                    ProviderId::Kimi => {
                        let provider = state.settings.provider(&route).map_err(storage_error)?;
                        let windows = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            provider.quota(),
                        )
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or_default();
                        (windows, Vec::new())
                    }
                    ProviderId::Deepseek => {
                        let provider = state.settings.provider(&route).map_err(storage_error)?;
                        (Vec::new(), provider.balance().await.map_err(storage_error)?)
                    }
                    _ => (Vec::new(), Vec::new()),
                };
                Ok(json!({"route": route, "windows": windows, "balances": balances}))
            }
            "account.usage" => {
                #[derive(Deserialize)]
                struct UsageRequest {
                    #[serde(default)]
                    days: Option<u64>,
                }
                let UsageRequest { days } = params(request.params)?;
                let days = days.unwrap_or(7).clamp(1, 90);
                let since = (chrono::Utc::now() - chrono::Duration::days(days as i64))
                    .format("%Y-%m-%d")
                    .to_string();
                let mut accounts: Vec<Value> = {
                    let catalog = state.catalog.lock().expect("catalog");
                    let rows = catalog.quota_report(&since).map_err(storage_error)?;
                    let mut report: std::collections::BTreeMap<
                        (String, String),
                        Vec<paper_session::QuotaUsageRow>,
                    > = std::collections::BTreeMap::new();
                    for row in rows {
                        report
                            .entry((row.account.clone(), row.auth.clone()))
                            .or_default()
                            .push(row);
                    }
                    report
                        .iter()
                        .map(|((account, auth), rows)| {
                            let quota = catalog.quota_state(account).ok().flatten().map(|state| {
                                json!({
                                    "used_percent": state.used_percent,
                                    "window_minutes": state.window_minutes,
                                    "resets_at": state.resets_at,
                                    "observed_at": state.observed_at,
                                    "exhausted_until": state.exhausted_until,
                                })
                            });
                            let fresh: i64 = rows.iter().map(|row| row.fresh_input).sum();
                            let cached: i64 = rows.iter().map(|row| row.cached_input).sum();
                            let output: i64 = rows.iter().map(|row| row.output).sum();
                            let turns: i64 = rows.iter().map(|row| row.turns).sum();
                            json!({
                                "account": account,
                                "auth": auth,
                                "quota": quota,
                                "fresh_input": fresh,
                                "cached_input": cached,
                                "output": output,
                                "turns": turns,
                                "usage": rows.iter().map(|row| json!({
                                    "day": row.day,
                                    "model": row.model,
                                    "fresh_input": row.fresh_input,
                                    "cached_input": row.cached_input,
                                    "output": row.output,
                                    "turns": row.turns,
                                })).collect::<Vec<_>>(),
                            })
                        })
                        .collect()
                };
                if accounts
                    .iter()
                    .any(|account| account["account"] == "api-key:kimi")
                {
                    let route = Route {
                        provider: ProviderId::Kimi,
                        ..Route::default()
                    };
                    if let Ok(provider) = state.settings.provider(&route) {
                        if let Ok(windows) = provider.quota().await {
                            if !windows.is_empty() {
                                if let Ok(windows) = serde_json::to_value(windows) {
                                    for account in &mut accounts {
                                        if account["account"] == "api-key:kimi" {
                                            account["quota_windows"] = windows.clone();
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(json!({"days": days, "since": since, "accounts": accounts}))
            }
            "session.list" => Ok(json!({
                "sessions": state.catalog.lock().expect("catalog").list().map_err(storage_error)?,
                "errors": state.damaged,
            })),
            "session.resolve" => {
                let Lookup { session_id } = params(request.params)?;
                Ok(json!(state.resolve(&session_id.0)?))
            }
            "session.resume" => {
                let CreateOrResume {
                    session_id,
                    cwd,
                    model,
                    provider,
                    auth,
                    account,
                } = params(request.params)?;
                let meta = state.resolve(&session_id.0)?;
                let selected =
                    Selection::resolve(&meta.selection(), provider.as_deref(), model.as_deref())
                        .map_err(selection_error)?;
                let cwd = cwd
                    .map(fs::canonicalize)
                    .transpose()
                    .map_err(|error| RpcError::new(-32602, format!("Invalid cwd: {error}")))?;
                if cwd.is_some_and(|cwd| cwd != Path::new(&meta.cwd))
                    || selected.slug() != meta.selection().slug()
                    || selected.route != meta.route
                    || auth.is_some_and(|auth| auth != meta.route.auth)
                    || account.is_some_and(|account| Some(account) != meta.route.account)
                {
                    return Err(RpcError::new(
                        -32602,
                        "Resume settings conflict with stored session",
                    ));
                }
                forward(&state.session(&meta.id)?, Command::Resume).await
            }
            "session.close" => {
                let Lookup { session_id } = params(request.params)?;
                let meta = state.resolve(&session_id.0)?;
                forward(&state.session(&meta.id)?, Command::Close).await
            }
            "session.delete" => {
                let Lookup { session_id } = params(request.params)?;
                forward(&state.session(&session_id)?, Command::Delete).await
            }
            "session.export" => {
                let Export {
                    session_id,
                    path,
                    include_draft,
                } = params(request.params)?;
                let meta = state.resolve(&session_id.0)?;
                forward(&state.session(&meta.id)?, |reply| Command::Export {
                    path,
                    include_draft,
                    reply,
                })
                .await
            }
            "session.import" => {
                let Import { path, cwd, name } = params(request.params)?;
                let state = Arc::clone(state);
                tokio::task::spawn_blocking(move || {
                    crate::archive::import(&path, &cwd, name, &state.state_dir, &state.catalog)
                        .map_err(|e| storage_error(format!("{e:#}")))
                })
                .await
                .map_err(storage_error)?
            }
            "session.fork" => {
                let Fork {
                    name,
                    source_id,
                    through_seq,
                } = params(request.params)?;
                validate_session_name(name.as_deref())?;
                let meta = state.resolve(&source_id.0)?;
                forward(&state.session(&meta.id)?, |reply| Command::Fork {
                    through: through_seq,
                    name,
                    state: state.state_dir.clone(),
                    reply,
                })
                .await
            }
            "session.active_agents" => {
                let id: SessionId = params(request.params["session_id"].clone())?;
                let labels = state
                    .catalog
                    .lock()
                    .expect("catalog")
                    .active_agent_labels(&id)
                    .map_err(storage_error)?;
                let agents: Vec<_> = labels
                    .iter()
                    .map(|label| {
                        let line = label
                            .lines()
                            .map(str::trim)
                            .find(|s| !s.is_empty())
                            .unwrap_or("Working");
                        state.settings.redactor.text(line)
                    })
                    .collect();
                Ok(json!({"agents":agents}))
            }
            "session.preference" => {
                let Preference {
                    session_id,
                    block_id,
                    collapsed,
                } = params(request.params)?;
                if !self.attached.contains_key(&session_id.0)
                    || block_id.len() > 256
                    || block_id.is_empty()
                {
                    return Err(RpcError::new(-32602, "Invalid view preference"));
                }
                state
                    .catalog
                    .lock()
                    .expect("catalog")
                    .preference(&session_id, &block_id, collapsed)
                    .map_err(storage_error)?;
                Ok(json!({"saved": true}))
            }
            "session.create" => {
                let Create {
                    preset_from,
                    preset,
                    cwd,
                    model,
                    name,
                    provider,
                    task_class,
                    auth,
                    account,
                    reuse_last_model,
                } = params(request.params)?;
                validate_session_name(name.as_deref())?;
                if !cwd.is_absolute() || !cwd.is_dir() {
                    return Err(RpcError::new(
                        -32602,
                        "cwd must be an existing absolute directory",
                    ));
                }
                let cwd = fs::canonicalize(cwd)
                    .map_err(|error| RpcError::new(-32602, format!("Invalid cwd: {error}")))?;
                let inherited = preset_from.map(|id| state.resolve(&id.0)).transpose()?;
                let (preset, initial_effort) = if let Some(source) = &inherited {
                    let preset = source.preset.clone().ok_or_else(|| {
                        RpcError::new(-32602, "Source preset is no longer active")
                    })?;
                    (Some(preset), source.effort)
                } else if let Some(name) = preset {
                    let preset = state
                        .settings
                        .preset(&name, account.clone())
                        .map_err(selection_error)?;
                    let effort = preset.main.effort;
                    (Some(Box::new(preset)), effort)
                } else {
                    (None, Default::default())
                };
                let saved: Option<Selection> = (preset.is_none()
                    && reuse_last_model
                    && provider.is_none()
                    && model.is_none()
                    && task_class.is_none()
                    && auth.is_none()
                    && account.is_none())
                .then(|| fs::read(state.state_dir.join("last-model.json")).ok())
                .flatten()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
                let selection = if let Some(source) = inherited {
                    source.selection()
                } else if let Some(preset) = &preset {
                    state
                        .settings
                        .validate_preset(preset)
                        .map_err(selection_error)?;
                    preset.main.selection.clone()
                } else if let Some(saved) = saved {
                    let unavailable = || {
                        RpcError::new(-32602, "The last-used model is no longer available")
                            .with_data(json!({"kind":"last_model_unavailable"}))
                    };
                    let adapter = state
                        .settings
                        .provider(&saved.route)
                        .map_err(|_| unavailable())?;
                    if let Ok(Ok(models)) =
                        tokio::time::timeout(std::time::Duration::from_secs(3), adapter.models())
                            .await
                    {
                        if !models
                            .iter()
                            .any(|name| name == saved.slug() || name == &saved.model)
                        {
                            return Err(unavailable());
                        }
                    }
                    saved
                } else {
                    state
                        .settings
                        .select(
                            &state.selection,
                            provider.as_deref(),
                            model.as_deref(),
                            task_class,
                            auth,
                            account.as_deref(),
                        )
                        .map_err(selection_error)?
                };
                let id = SessionId::fresh();
                Session::create(
                    id.clone(),
                    &state.state_dir,
                    &cwd,
                    &selection,
                    name,
                    None,
                    preset,
                    initial_effort,
                    state.settings.clone(),
                    state.catalog.clone(),
                )?;
                Ok(json!({"session_id":id}))
            }
            "session.attach" => {
                let Attach {
                    session_id,
                    last_event_id,
                    format,
                    tail,
                    cursor_token,
                } = params(request.params)?;
                let sender = state.session(&session_id)?;
                if format.is_some_and(|version| version != 1)
                    || (tail.is_some() && format.is_none())
                {
                    return Err(RpcError::new(-32006, "Unsupported paged attach format"));
                }
                let generation = format.map(|_| {
                    self.generation += 1;
                    self.generation
                });
                let subscriber = Subscriber {
                    id: self.id,
                    events: self.events.clone(),
                    disconnected: self.disconnected.clone(),
                    wake: generation.map(|_| self.wake.clone()),
                };
                let mut snapshot = forward(&sender, |reply| Command::Attach {
                    after: last_event_id,
                    tail,
                    cursor_token,
                    subscriber,
                    reply,
                })
                .await?;
                let watermark = snapshot["watermark"].as_u64().expect("snapshot watermark");
                self.attached.insert(
                    session_id.0,
                    Attachment {
                        sender,
                        watermark,
                        cursor: snapshot["after"].as_u64().expect("snapshot cursor"),
                        generation,
                        ready: false,
                    },
                );
                if let Some(generation) = generation {
                    snapshot["generation"] = json!(generation);
                }
                Ok(snapshot)
            }
            "session.page" => {
                let Page {
                    session_id,
                    generation,
                    after,
                } = params(request.params)?;
                let attachment = self.attachment(&session_id, generation)?;
                if attachment.ready || after != attachment.cursor {
                    return Err(RpcError::new(-32602, "Unexpected replay cursor"));
                }
                let through = attachment.watermark;
                let page = forward(&attachment.sender, |reply| Command::Page {
                    after,
                    through: Some(through),
                    reply,
                })
                .await?;
                attachment.cursor = page["through"].as_u64().expect("page cursor");
                Ok(page)
            }
            "session.ready" => {
                let Page {
                    session_id,
                    generation,
                    after,
                } = params(request.params)?;
                let attachment = self.attachment(&session_id, generation)?;
                if after != attachment.watermark || after != attachment.cursor {
                    return Err(RpcError::new(
                        -32602,
                        "Replay has not reached the attachment watermark",
                    ));
                }
                attachment.ready = true;
                self.wake.notify_one();
                Ok(json!({"ready": true}))
            }
            "session.activity_start" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct ActivityStart {
                    session_id: SessionId,
                    before: u64,
                    cursor_token: SessionId,
                }
                let ActivityStart {
                    session_id,
                    before,
                    cursor_token,
                } = params(request.params)?;
                forward(&state.session(&session_id)?, |reply| {
                    Command::ActivityStart {
                        before,
                        token: cursor_token,
                        reply,
                    }
                })
                .await
            }
            "session.history" => {
                let History {
                    session_id,
                    after,
                    through,
                    cursor_token,
                    trailing_images,
                } = params(request.params)?;
                if through <= after || through - after > rpc::HISTORY_PAGE {
                    return Err(RpcError::new(-32602, "Invalid history window"));
                }
                forward(&state.session(&session_id)?, |reply| Command::History {
                    after,
                    through,
                    token: cursor_token,
                    trailing_images: trailing_images.unwrap_or(true),
                    reply,
                })
                .await
            }
            "session.detach" => {
                let Lookup { session_id } = params(request.params)?;
                if let Some(attachment) = self.attached.remove(&session_id.0) {
                    let _ = attachment.sender.send(Command::Detach(self.id)).await;
                }
                Ok(json!({"detached": true}))
            }
            "project.memory.list" | "project.memory.save" | "project.memory.delete" => {
                let ProjectMemoryArgs {
                    session_id,
                    text,
                    id,
                } = params(request.params)?;
                let meta = state.resolve(&session_id.0)?;
                let method = request.method;
                let state = Arc::clone(state);
                tokio::task::spawn_blocking(move || {
                    let repo = crate::workspace::repository(Path::new(&meta.cwd))
                        .ok_or_else(|| RpcError::new(-32602, "Project memory requires a Git repository"))?;
                    let catalog = state.catalog.lock().expect("catalog");
                    match method.as_str() {
                        "project.memory.save" => {
                            let id = crate::project_memory::save(
                                &catalog, &state.settings.redactor, &repo, text.as_deref().unwrap_or_default(),
                            )?;
                            Ok(json!({"id":id}))
                        }
                        "project.memory.delete" => {
                            let id = id.filter(|id| *id > 0).ok_or_else(|| RpcError::new(-32602, "Expected a positive note ID"))?;
                            let deleted = catalog.forget_project_memory(&repo, id).map_err(storage_error)?;
                            Ok(json!({"deleted":deleted}))
                        }
                        _ => {
                            let entries = catalog.project_memory(&repo).map_err(storage_error)?;
                            let mut value = json!({"notes":entries.into_iter().map(|(id,text)| json!({"id":id,"text":text})).collect::<Vec<_>>()});
                            state.settings.redactor.value(&mut value);
                            Ok(value)
                        }
                    }
                }).await.map_err(storage_error)?
            }
            "agent.list" | "agent.send" | "agent.claim" | "agent.release" | "agent.spawn"
            | "agent.wait" | "schedule.list" | "schedule.create" | "schedule.delete"
            | "schedule.wake" | "session.info" | "session.model" | "session.effort"
            | "session.preset" | "session.goal" | "session.rename" | "shell.monitor"
            | "skill.list" => {
                let mut args = request.params;
                let id = args
                    .as_object_mut()
                    .and_then(|obj| obj.remove("session_id"))
                    .ok_or_else(|| RpcError::new(-32602, "Expected session_id"))?;
                let session_id: SessionId = params(id)?;
                let meta = state.resolve(&session_id.0)?;
                if request.method == "agent.list" {
                    state
                        .catalog
                        .lock()
                        .expect("catalog")
                        .peer_list(&args, (state.settings.clock)())
                        .map_err(storage_error)
                } else if request.method == "schedule.list" {
                    let listing = state
                        .catalog
                        .lock()
                        .expect("catalog")
                        .schedule_listing(&meta.id)
                        .map_err(storage_error)?;
                    Ok(json!(listing))
                } else if request.method == "skill.list" {
                    let paths = state.settings.skill_paths.clone();
                    let mut listing = tokio::task::spawn_blocking(move || {
                        let skills = paths.discover(Path::new(&meta.cwd));
                        json!({"skills":skills.list().collect::<Vec<_>>()})
                    })
                    .await
                    .map_err(storage_error)?;
                    state.settings.redactor.value(&mut listing);
                    Ok(listing)
                } else {
                    forward(&state.session(&meta.id)?, |reply| Command::Operation {
                        method: request.method,
                        args,
                        start_seq: None,
                        reply,
                    })
                    .await
                }
            }
            "session.submission" => {
                let Submission {
                    session_id,
                    submission_id,
                } = params(request.params)?;
                forward(&state.session(&session_id)?, |reply| Command::Submission {
                    id: submission_id,
                    reply,
                })
                .await
            }
            "session.prompt" => {
                let Prompt {
                    queue_if_busy,
                    session_id,
                    text,
                    submission_id,
                } = params(request.params)?;
                if text.len() > 1024 * 1024 {
                    return Err(RpcError::new(-32602, "Prompt exceeds size limit"));
                }
                if submission_id.as_ref().is_some_and(|id| {
                    id.starts_with("input_")
                        || id.is_empty()
                        || id.len() > 128
                        || !id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                }) {
                    return Err(RpcError::new(-32602, "Invalid submission ID"));
                }
                forward(&state.session(&session_id)?, |reply| Command::Prompt {
                    text,
                    submission: submission_id,
                    queue_if_busy,
                    reply,
                })
                .await
            }
            "session.answer" => {
                #[derive(Deserialize)]
                struct Answer {
                    session_id: SessionId,
                    question_id: paper_core::ids::QuestionId,
                    answers: Vec<Value>,
                }
                let Answer {
                    session_id,
                    question_id,
                    answers,
                } = params(request.params)?;
                let meta = state.resolve(&session_id.0)?;
                forward(&state.session(&meta.id)?, |reply| Command::Answer {
                    id: question_id,
                    answers,
                    reply,
                })
                .await
            }
            "session.cancel" => {
                let Cancel {
                    session_id,
                    turn_id,
                } = params(request.params)?;
                forward(&state.session(&session_id)?, |reply| Command::Cancel {
                    id: turn_id,
                    reply,
                })
                .await
            }
            _ => Err(RpcError::new(-32601, "Unknown RPC method")),
        }
    }
}

impl Connection {
    fn attachment(&mut self, id: &SessionId, generation: u64) -> Result<&mut Attachment, RpcError> {
        self.attached
            .get_mut(&id.0)
            .filter(|attachment| attachment.generation == Some(generation))
            .ok_or_else(|| RpcError::new(-32006, "Attachment generation expired"))
    }
}

impl State {
    async fn dispatch_inputs(self: &Arc<Self>) {
        let mut waiting_after = String::new();
        while !self.shutdown.is_cancelled() {
            let now = (self.settings.clock)();
            let (firing, inputs, waiting, next) = {
                let mut catalog = self.catalog.lock().expect("catalog");
                if let Err(error) = catalog.dispatch_notices() {
                    eprintln!("paperd: completion delivery: {error}");
                }
                (
                    catalog.fire_due(now),
                    catalog.pending_inputs(),
                    catalog.waiting_due(now, &waiting_after),
                    catalog.next_due(),
                )
            };
            let mut progressed = match &firing {
                Ok(batch) => {
                    for failure in &batch.failures {
                        eprintln!(
                            "paperd: schedule {} (session {}): {}",
                            failure.id.0, failure.session_id.0, failure.error
                        );
                    }
                    for id in &batch.count_changed_sessions {
                        if let Ok(sender) = self.session(id) {
                            let _ = forward(&sender, Command::RefreshScheduleCount).await;
                        }
                    }
                    batch.scanned == 32
                }
                Err(error) => {
                    eprintln!("paperd: schedule scan: {error:#}");
                    false
                }
            };
            match waiting {
                Ok(waiting) => {
                    if waiting.len() == 32 {
                        waiting_after.clone_from(&waiting.last().expect("full page").0);
                        progressed = true;
                    } else {
                        waiting_after.clear();
                    }
                    for id in waiting {
                        if self.shutdown.is_cancelled() {
                            return;
                        }
                        if let Ok(sender) = self.session(&id) {
                            let _ = forward(&sender, Command::CheckWaiting).await;
                        }
                    }
                }
                Err(error) => eprintln!("paperd: question deadline scan: {error}"),
            }
            match inputs {
                Ok(inputs) => {
                    for input in inputs {
                        if self.shutdown.is_cancelled() {
                            return;
                        }
                        match self.session(&input.session_id) {
                            Ok(sender) => {
                                let result =
                                    forward(&sender, |reply| Command::Input(input, reply)).await;
                                progressed |= result.is_ok();
                            }
                            Err(error) => eprintln!("paperd: input dispatch: {}", error.message),
                        }
                    }
                }
                Err(error) => eprintln!("paperd: input queue scan: {error:#}"),
            }
            if progressed {
                tokio::task::yield_now().await;
                continue;
            }
            let delay = match next {
                Ok(Some(at)) if firing.is_ok() => (at - (self.settings.clock)())
                    .to_std()
                    .unwrap_or_default()
                    .min(Duration::from_secs(1)),
                Ok(_) => Duration::from_secs(1),
                Err(error) => {
                    eprintln!("paperd: next schedule deadline: {error}");
                    Duration::from_secs(1)
                }
            };
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                _ = self.settings.dispatch.notified() => {},
                _ = tokio::time::sleep(delay) => {},
            }
        }
    }

    fn resolve(&self, query: &str) -> Result<paper_core::session::SessionMeta, RpcError> {
        if let Some(error) = self.damaged.get(&SessionId(query.into())) {
            return Err(storage_error(error));
        }
        let mut matches = self
            .catalog
            .lock()
            .expect("catalog")
            .lookup(query)
            .map_err(storage_error)?
            .into_iter();
        let first = matches
            .next()
            .ok_or_else(|| RpcError::new(-32001, format!("Unknown session {query}")))?;
        let candidates: Vec<_> = matches.map(|meta| meta.id.0).collect();
        if candidates.is_empty() {
            return Ok(first);
        }
        let mut ids = vec![first.id.0];
        ids.extend(candidates);
        Err(RpcError::new(
            -32007,
            format!("Ambiguous session name {query}: {}", ids.join(", ")),
        )
        .with_data(json!({"candidates":ids})))
    }

    pub(crate) fn session(
        self: &Arc<Self>,
        id: &SessionId,
    ) -> Result<mpsc::Sender<Command>, RpcError> {
        let mut sessions = self.sessions.lock().expect("session registry");
        match sessions.get(id) {
            Some(SessionEntry::Running(sender)) => return Ok(sender.clone()),
            Some(SessionEntry::Failed) => return Err(storage_error("previous write failed")),
            None => {}
        }
        let meta = self.resolve(&id.0)?;
        if meta.id != *id {
            return Err(RpcError::new(-32001, "Expected an exact session ID"));
        }
        let index = self
            .catalog
            .lock()
            .expect("catalog")
            .indexed(id)
            .map_err(storage_error)?;
        let stored = Stored::load(&self.state_dir, id.clone(), index).map_err(storage_error)?;
        let session = Session::new(
            stored,
            self.settings.clone(),
            self.catalog.clone(),
            Arc::downgrade(self),
        );
        let sender = session.spawn(
            &self.tasks,
            self.shutdown.clone(),
            Arc::downgrade(&self.sessions),
        );
        sessions.insert(id.clone(), SessionEntry::Running(sender.clone()));
        Ok(sender)
    }
}

pub(crate) async fn forward(
    sender: &mpsc::Sender<Command>,
    command: impl FnOnce(Reply) -> Command,
) -> Result<Value, RpcError> {
    let (reply, result) = oneshot::channel();
    let stopped = || RpcError::new(-32005, "Session task unavailable");
    sender.send(command(reply)).await.map_err(|_| stopped())?;
    result.await.map_err(|_| stopped())?
}

fn selection_error(error: anyhow::Error) -> RpcError {
    let reply = RpcError::new(-32602, error.to_string());
    if error.is::<MissingCredential>() {
        reply.with_data(json!({"kind":"credential_required"}))
    } else {
        reply
    }
}

fn valid_request(request: &Request) -> bool {
    request.jsonrpc == "2.0"
        && request
            .id
            .as_ref()
            .is_none_or(|id| id.is_number() || id.is_string())
}

fn params<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, RpcError> {
    serde_json::from_value(value).map_err(|_| RpcError::new(-32602, "Invalid method parameters"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Initialize {
    client_info: ClientInfo,
    #[serde(default = "default_protocol")]
    protocol_version: u32,
}

fn default_protocol() -> u32 {
    PROTOCOL_VERSION
}

#[derive(Deserialize)]
struct ClientInfo {
    name: String,
    version: String,
}

#[derive(Deserialize)]
struct Create {
    preset_from: Option<SessionId>,
    preset: Option<String>,
    #[serde(default)]
    reuse_last_model: bool,
    cwd: PathBuf,
    model: Option<String>,
    name: Option<String>,
    provider: Option<String>,
    task_class: Option<TaskClass>,
    auth: Option<AuthMode>,
    account: Option<String>,
}

#[derive(Deserialize)]
struct ProjectMemoryArgs {
    session_id: SessionId,
    text: Option<String>,
    id: Option<i64>,
}

#[derive(Deserialize)]
struct Attach {
    session_id: SessionId,
    #[serde(default, rename = "lastEventId", alias = "last_event_id")]
    last_event_id: u64,
    format: Option<u32>,
    tail: Option<u64>,
    cursor_token: Option<SessionId>,
}

#[derive(Deserialize)]
struct Prompt {
    #[serde(default)]
    queue_if_busy: bool,
    session_id: SessionId,
    text: String,
    submission_id: Option<String>,
}

#[derive(Deserialize)]
struct Cancel {
    session_id: SessionId,
    turn_id: TurnId,
}

#[derive(Deserialize)]
struct Lookup {
    session_id: SessionId,
}

#[derive(Deserialize)]
struct CreateOrResume {
    session_id: SessionId,
    cwd: Option<PathBuf>,
    model: Option<String>,
    provider: Option<String>,
    auth: Option<AuthMode>,
    account: Option<String>,
}

#[derive(Deserialize)]
struct Export {
    session_id: SessionId,
    path: PathBuf,
    #[serde(default)]
    include_draft: bool,
}

#[derive(Deserialize)]
struct Import {
    path: PathBuf,
    cwd: PathBuf,
    name: Option<String>,
}

fn validate_session_name(name: Option<&str>) -> Result<(), RpcError> {
    if name.is_some_and(|name| name.trim().is_empty() || name.len() > 256) {
        return Err(RpcError::new(
            -32602,
            "Session name must contain 1 to 256 bytes",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Fork {
    name: Option<String>,
    source_id: SessionId,
    through_seq: u64,
}

#[derive(Deserialize)]
struct Preference {
    session_id: SessionId,
    block_id: String,
    collapsed: bool,
}

#[derive(Deserialize)]
struct Page {
    session_id: SessionId,
    generation: u64,
    after: u64,
}

#[derive(Deserialize)]
struct History {
    session_id: SessionId,
    after: u64,
    through: u64,
    cursor_token: SessionId,
    trailing_images: Option<bool>,
}

#[derive(Deserialize)]
struct Submission {
    session_id: SessionId,
    submission_id: String,
}

impl State {
    pub(super) fn initialize_child(&self, spawn: &paper_core::peer::Spawn) -> Result<(), RpcError> {
        if self
            .catalog
            .lock()
            .expect("catalog")
            .lookup(&spawn.child.0)
            .map_err(storage_error)?
            .is_empty()
        {
            Session::create(
                spawn.child.clone(),
                &self.state_dir,
                Path::new(&spawn.cwd),
                &Selection {
                    model: spawn.model.clone(),
                    route: spawn.route.clone(),
                },
                None,
                Some(spawn.policy.clone()),
                spawn.preset.clone(),
                spawn
                    .preset
                    .as_ref()
                    .map(|p| p.main.effort)
                    .unwrap_or_default(),
                self.settings.clone(),
                self.catalog.clone(),
            )?;
        }
        self.catalog
            .lock()
            .expect("catalog")
            .start_child(spawn)
            .map_err(storage_error)?;
        self.settings.dispatch.notify_one();
        Ok(())
    }
}
