use crate::{
    client::{rpc_failure, write_json, Client},
    interactive, Daemon, Operation, Selection,
};
use anyhow::{bail, ensure, Context, Result};
use paper_core::{config::Paths, event::Record, session::SessionMeta};
use serde_json::{json, Value};
use std::{process::Stdio, time::Duration};
use tokio::{
    signal::unix::{signal, SignalKind},
    time::{sleep, timeout},
};

pub(crate) async fn run(operation: Operation, selection: Selection) -> Result<u8> {
    match operation {
        Operation::Attach { session } => return interactive::run(Some(session), selection).await,
        Operation::Daemon { operation } => return daemon(operation).await,
        _ => {}
    }
    let mut client = Client::handshake().await?;
    match operation {
        Operation::Ls => {
            let value = client.call("session.list", json!({})).await?;
            for meta in session_list(&value)? {
                println!(
                    "{}\t{}\t{}\t{}\t{}\t{}",
                    meta.id.0,
                    meta.name,
                    status(&meta),
                    meta.updated_at.to_rfc3339(),
                    meta.model,
                    meta.cwd
                );
            }
            if let Some(errors) = value["errors"].as_object() {
                for error in errors.values().filter_map(Value::as_str) {
                    eprintln!("paper: {error}");
                }
            }
        }
        Operation::Logs {
            session,
            tail,
            follow,
        } => logs(client, &session, tail, follow).await?,
        Operation::Answer {
            session,
            question_id,
            answers,
        } => {
            let answers: Vec<Value> =
                serde_json::from_str(&answers).context("Expected a JSON array of answers")?;
            let result = client
                .call(
                    "session.answer",
                    json!({"session_id":session,"question_id":question_id,"answers":answers}),
                )
                .await?;
            println!("{result}");
        }
        Operation::Kill { session } => {
            client
                .call("session.close", json!({"session_id":session}))
                .await?;
        }
        Operation::Fork { session, at } => {
            let fork = client
                .call(
                    "session.fork",
                    json!({"source_id":session, "through_seq":at}),
                )
                .await?;
            println!(
                "{}",
                fork["session_id"].as_str().context("Missing fork ID")?
            );
        }
        Operation::Attach { .. } | Operation::Daemon { .. } => unreachable!(),
    }
    Ok(0)
}

pub(crate) fn status(meta: &SessionMeta) -> &'static str {
    if meta.archived {
        "archived"
    } else {
        match meta.status {
            paper_core::event::Status::Idle => "idle",
            paper_core::event::Status::Busy => "busy",
            paper_core::event::Status::Waiting => "waiting",
            paper_core::event::Status::Error => "error",
        }
    }
}

pub(crate) fn session_list(reply: &Value) -> Result<Vec<SessionMeta>> {
    Ok(serde_json::from_value(reply["sessions"].clone())?)
}

async fn logs(mut client: Client, name: &str, tail: Option<u64>, follow: bool) -> Result<()> {
    let session = client.resolve(name).await?.id;
    let baseline = client.baseline(&session, 0, tail, None).await?;
    let mut seq = baseline.after;
    let mut stdout = tokio::io::stdout();
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let result = tokio::select! {
        result = async {
            while seq < baseline.watermark {
                for record in client.page(&baseline, seq).await? {
                    seq = record.seq;
                    write_json(&mut stdout, &json!(record)).await?;
                }
            }
            if follow {
                client.ready(&baseline).await?;
                loop {
                    let frame = client.next().await?;
                    match frame["method"].as_str() {
                        Some("session.event") => {
                            let record: Record = serde_json::from_value(frame["params"].clone())?;
                            ensure!(record.session_id == session && record.seq == seq + 1, "Log sequence gap");
                            seq = record.seq;
                            write_json(&mut stdout, &frame["params"]).await?;
                        }
                        Some("session.error") => return rpc_failure(&frame["params"]["error"]),
                        _ => {}
                    }
                }
            }
            Ok(())
        } => result,
        _ = interrupt.recv() => return Ok(()),
        _ = terminate.recv() => return Ok(()),
    };
    if result.is_ok() {
        client
            .call("session.detach", json!({"session_id":session}))
            .await?;
    }
    result
}

async fn daemon(operation: Daemon) -> Result<u8> {
    match operation {
        Daemon::Status => {
            let status = daemon_status().await.context("paperd is unavailable")?;
            println!("paperd running (PID {})", status["pid"]);
        }
        Daemon::Stop => {
            let mut client = timeout(Duration::from_secs(2), Client::handshake()).await??;
            client.call("daemon.stop", json!({})).await?;
            let socket = Paths::resolve()?.socket;
            timeout(Duration::from_secs(8), async {
                while socket.exists() {
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .context("Timed out waiting for paperd to stop")?;
            println!("paperd stopped");
        }
        Daemon::Start => {
            if let Ok(status) = daemon_status().await {
                println!("paperd running (PID {})", status["pid"]);
                return Ok(0);
            }
            let paths = Paths::resolve()?;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&paths.state)?;
            let log_path = paths.state.join("paperd.log");
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            let log = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(&log_path)?;
            let daemon = std::env::current_exe()?.with_file_name("paperd");
            let mut process = tokio::process::Command::new(daemon)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(log))
                .process_group(0)
                .spawn()
                .context("Start the installed sibling paperd")?;
            let status = timeout(Duration::from_secs(8), async {
                loop {
                    if let Ok(status) = daemon_status().await {
                        return Ok::<_, anyhow::Error>(status);
                    }
                    if let Some(exit) = process.try_wait()? {
                        // Another start may have won ownership and still be recovering.
                        if !paths.socket.exists() {
                            bail!("paperd exited with {exit}. See {}", log_path.display());
                        }
                    }
                    sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .with_context(|| {
                format!("Timed out waiting for paperd. See {}", log_path.display())
            })??;
            println!("paperd running (PID {})", status["pid"]);
        }
    }
    Ok(0)
}

async fn daemon_status() -> Result<Value> {
    timeout(Duration::from_millis(500), async {
        Client::handshake()
            .await?
            .call("daemon.status", json!({}))
            .await
    })
    .await?
}
