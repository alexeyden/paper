use crate::{
    redact::Redactor,
    session::{Command, Reply, Session, Settings, Subscriber},
};
use anyhow::{ensure, Context, Result};
use paper_core::{
    ids::{SessionId, TurnId},
    rpc::{self, Request, RpcError, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, PROTOCOL_VERSION},
};
use paper_providers::Provider;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, Permissions},
    io,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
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

struct State {
    sessions: Mutex<HashMap<SessionId, mpsc::Sender<Command>>>,
    state_dir: PathBuf,
    model: String,
    settings: Settings,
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
        ensure!(max_steps > 0, "max_steps must be positive");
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
        let listener = UnixListener::bind(socket).map_err(|e| {
            if e.kind() == io::ErrorKind::AddrInUse {
                anyhow::anyhow!("paperd socket address already in use: {}", socket.display())
            } else {
                anyhow::Error::new(e).context(format!("bind {}", socket.display()))
            }
        })?;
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
        Ok(Self {
            listener,
            socket: guard,
            state: Arc::new(State {
                sessions: Mutex::default(),
                state_dir,
                model,
                settings: Settings {
                    provider,
                    max_steps,
                    shell_path,
                    redactor: Arc::new(Redactor::new(secrets)),
                },
                shutdown: CancellationToken::new(),
                tasks: TaskTracker::new(),
            }),
        })
    }

    pub async fn serve(self, stop: CancellationToken) -> Result<()> {
        let mut next_id = 0;
        let result = loop {
            let stream = tokio::select! {
                biased;
                _ = stop.cancelled() => break Ok(()),
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => break Err(error.into()),
                },
            };
            next_id += 1;
            let state = self.state.clone();
            self.state.tasks.spawn(connection(stream, state, next_id));
        };
        drop(self.listener);
        self.state.shutdown.cancel();
        self.state.tasks.close();
        self.state.tasks.wait().await;
        drop(self.socket);
        result
    }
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
}

struct Attachment {
    sender: mpsc::Sender<Command>,
    watermark: u64,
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
    };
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
            event = notifications.recv() => match event {
                Some(message) if conn.is_after_snapshot(&message) => message,
                Some(_) => continue,
                None => break,
            },
        };
        if write(&mut writer, &message).await.is_err() {
            break;
        }
    }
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
            .zip(params["seq"].as_u64())
            .is_none_or(|(attachment, seq)| seq > attachment.watermark)
    }

    async fn request(&mut self, state: &State, frame: &[u8]) -> Option<Value> {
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
        if id.is_none() && request.method != "initialized" {
            return None;
        }
        let result = self.dispatch(state, request, id.is_some()).await;
        id.map(|id| rpc::response(id, result))
    }

    async fn dispatch(
        &mut self,
        state: &State,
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
                    json!({"serverInfo":{"name":"paperd","version":env!("CARGO_PKG_VERSION")},"protocolVersion":PROTOCOL_VERSION}),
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
            "session.create" => {
                let Create { cwd, model } = params(request.params)?;
                if !cwd.is_absolute() || !cwd.is_dir() {
                    return Err(RpcError::new(
                        -32602,
                        "cwd must be an existing absolute directory",
                    ));
                }
                let model = model.unwrap_or_else(|| state.model.clone());
                if model.trim().is_empty() {
                    return Err(RpcError::new(-32602, "model must not be empty"));
                }
                let id = SessionId::fresh();
                let session = Session::create(
                    id.clone(),
                    &state.state_dir,
                    cwd,
                    model,
                    state.settings.clone(),
                )?;
                let sender = session.spawn(&state.tasks, state.shutdown.clone());
                state
                    .sessions
                    .lock()
                    .expect("session registry")
                    .insert(id.clone(), sender);
                Ok(json!({"session_id":id}))
            }
            "session.attach" => {
                let Attach {
                    session_id,
                    last_event_id,
                } = params(request.params)?;
                let sender = state.session(&session_id)?;
                let subscriber = Subscriber {
                    id: self.id,
                    events: self.events.clone(),
                    disconnected: self.disconnected.clone(),
                };
                let snapshot = forward(&sender, |reply| Command::Attach {
                    after: last_event_id,
                    subscriber,
                    reply,
                })
                .await?;
                let watermark = snapshot["watermark"].as_u64().expect("snapshot watermark");
                self.attached
                    .insert(session_id.0, Attachment { sender, watermark });
                Ok(snapshot)
            }
            "session.prompt" => {
                let Prompt { session_id, text } = params(request.params)?;
                forward(&state.session(&session_id)?, |reply| Command::Prompt {
                    text,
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

impl State {
    fn session(&self, id: &SessionId) -> Result<mpsc::Sender<Command>, RpcError> {
        self.sessions
            .lock()
            .expect("session registry")
            .get(id)
            .cloned()
            .ok_or_else(|| RpcError::new(-32001, "Unknown session"))
    }
}

async fn forward(
    sender: &mpsc::Sender<Command>,
    command: impl FnOnce(Reply) -> Command,
) -> Result<Value, RpcError> {
    let (reply, result) = oneshot::channel();
    let stopped = || RpcError::new(-32005, "Session task unavailable");
    sender.send(command(reply)).await.map_err(|_| stopped())?;
    result.await.map_err(|_| stopped())?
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
    cwd: PathBuf,
    model: Option<String>,
}

#[derive(Deserialize)]
struct Attach {
    session_id: SessionId,
    #[serde(default, rename = "lastEventId", alias = "last_event_id")]
    last_event_id: u64,
}

#[derive(Deserialize)]
struct Prompt {
    session_id: SessionId,
    text: String,
}

#[derive(Deserialize)]
struct Cancel {
    session_id: SessionId,
    turn_id: TurnId,
}
