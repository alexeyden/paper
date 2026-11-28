use anyhow::{bail, ensure, Context, Result};
use paper_core::{
    config::Paths,
    event::{Event, Outcome, Record},
    ids::{SessionId, TurnId},
    rpc::{self, RpcError, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, PROTOCOL_VERSION},
};
use serde_json::{json, Value};
use std::{collections::VecDeque, env, io, path::Path};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{
        unix::{OwnedReadHalf, OwnedWriteHalf},
        UnixStream,
    },
    signal::unix::{signal, SignalKind},
};

pub async fn run(prompt: String) -> Result<u8> {
    let paths = Paths::resolve()?;
    let mut client = Client::connect(&paths.socket).await?;
    let mut interrupt = signal(SignalKind::interrupt())?;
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
    let cwd = env::current_dir()?;
    let cwd = cwd
        .to_str()
        .context("Working directory must be valid UTF-8")?;
    let created = client.call("session.create", json!({"cwd":cwd})).await?;
    let session: SessionId = serde_json::from_value(created["session_id"].clone())?;
    let attached = client
        .call("session.attach", json!({"session_id":session}))
        .await?;
    let mut seq = attached["watermark"]
        .as_u64()
        .context("Missing snapshot watermark")?;
    let accepted = client
        .call(
            "session.prompt",
            json!({"session_id":session,"text":prompt}),
        )
        .await?;
    let turn: TurnId = serde_json::from_value(accepted["turn_id"].clone())?;
    let mut stdout = tokio::io::stdout();
    loop {
        let message = tokio::select! {
            biased;
            _ = interrupt.recv() => {
                match client.call("session.cancel", json!({"session_id":session,"turn_id":turn})).await {
                    Ok(_) => eprintln!("paper: Turn interrupted"),
                    Err(error) => eprintln!("paper: Could not send cancellation: {error:#}"),
                }
                return Ok(130);
            }
            frame = client.notification() => frame?,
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
                match record.event {
                    Event::TextDelta { text } => {
                        stdout.write_all(text.as_bytes()).await?;
                        stdout.flush().await?;
                    }
                    Event::TurnCompleted(_) => return Ok(0),
                    Event::TurnFailed(terminal) => {
                        let message = terminal.message.as_deref().unwrap_or("Turn failed");
                        if terminal.outcome == Outcome::Cancelled {
                            eprintln!("paper: {message}");
                            return Ok(130);
                        }
                        bail!("{message}");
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

fn rpc_failure<T>(value: &Value) -> Result<T> {
    let error: RpcError = serde_json::from_value(value.clone())?;
    bail!("{}", error.message)
}

struct Client {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    pending: Vec<u8>,
    notifications: VecDeque<Value>,
    next_id: u64,
}

impl Client {
    async fn connect(path: &Path) -> Result<Self> {
        let socket = match UnixStream::connect(path).await {
            Ok(socket) => socket,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                bail!(
                    "No daemon socket at {}. Start the daemon in another terminal with `paperd`.",
                    path.display()
                );
            }
            Err(e) => return Err(e).with_context(|| format!("Connect to {}", path.display())),
        };
        let (reader, writer) = socket.into_split();
        Ok(Self {
            reader: BufReader::new(reader),
            writer,
            pending: Vec::new(),
            notifications: VecDeque::new(),
            next_id: 0,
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

    async fn notification(&mut self) -> Result<Value> {
        if let Some(frame) = self.notifications.pop_front() {
            return Ok(frame);
        }
        let frame = self.read().await?;
        ensure!(
            frame["method"].is_string(),
            "Unexpected daemon RPC response"
        );
        Ok(frame)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let frame = self.read().await?;
            if frame["method"].is_string() {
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
