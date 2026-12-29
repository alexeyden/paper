use crate::{
    client::{rpc_failure, write_json, Client},
    interactive,
    terminal::Terminal,
    Auth, AuthMode, Config, Daemon, Operation, Selection,
};
use anyhow::{ensure, Context, Result};
use paper_core::{
    config::{Config as PaperConfig, Paths},
    event::Record,
    session::SessionMeta,
};
use serde_json::{json, Value};
use std::{
    io::{self, IsTerminal},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::{
    signal::unix::{signal, SignalKind},
    time::{sleep, timeout},
};

pub(crate) async fn run(operation: Operation, selection: Selection) -> Result<u8> {
    match operation {
        Operation::Attach { session } => {
            return interactive::run(Some(session), selection, false).await;
        }
        Operation::Daemon { operation } => return daemon(operation).await,
        Operation::Doctor => return doctor().await,
        Operation::Import { .. } | Operation::Export { .. }
            if !Paths::resolve()?.socket.exists() =>
        {
            start_daemon().await?;
        }
        _ => {}
    }
    let mut client = Client::handshake().await?;
    match operation {
        Operation::Auth { operation } => auth(&mut client, operation).await?,
        Operation::Config { operation } => {
            let (method, params) = match operation {
                Config::Get { key } => ("config.get", json!({"key":key})),
                Config::Set { key, value } => {
                    let value = serde_json::from_str(&value).unwrap_or(Value::String(value));
                    ("config.set", json!({"key":key,"value":value}))
                }
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&client.call(method, params).await?)?
            );
        }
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
        Operation::Usage { days } => {
            let value = client.call("account.usage", json!({"days":days})).await?;
            print_usage(&value);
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
        Operation::Export {
            session,
            file,
            output,
            include_draft,
        } => {
            let meta = client.resolve(&session).await?;
            let path = std::env::current_dir()?.join(
                file.or(output)
                    .unwrap_or_else(|| format!("{}.paper", meta.id.0).into()),
            );
            client
                .call(
                    "session.export",
                    json!({"session_id":meta.id,"path":path,"include_draft":include_draft}),
                )
                .await?;
            println!("{}", path.display());
        }
        Operation::Import { file, cwd, name } => {
            let path = file.canonicalize().context("Open session archive")?;
            let cwd = cwd.canonicalize().context("Resolve working directory")?;
            let imported = client
                .call("session.import", json!({"path":path,"cwd":cwd,"name":name}))
                .await?;
            println!(
                "{}",
                imported["session_id"]
                    .as_str()
                    .context("Missing imported session ID")?
            );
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
        Operation::Attach { .. } | Operation::Daemon { .. } | Operation::Doctor => unreachable!(),
    }
    Ok(0)
}

async fn doctor() -> Result<u8> {
    let sibling = sibling_daemon()?;
    let executable = sibling
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    let paths = Paths::resolve()?;
    let config = PaperConfig::load(&paths.config);
    let mut daemon = daemon_status().await;
    if let Ok(status) = &mut daemon {
        status["chatgpt"] = json!({
            "configured": status["chatgpt"]["accounts"].as_array().into_iter().flatten()
                .any(|account| account["signed_in"] == true),
            "pending": status["chatgpt"]["pending"] == true,
        });
    }
    let vge = if io::stdin().is_terminal() && io::stdout().is_terminal() {
        match Terminal::open(format!("paper.doctor.{}.", std::process::id())) {
            Ok(mut terminal) => match terminal.probe(&mut Vec::new()).await {
                Ok(caps) => json!({"available":true,"cell":caps.cell,"commands":caps.commands}),
                Err(error) => json!({"available":false,"message":error.to_string()}),
            },
            Err(error) => json!({"available":false,"message":error.to_string()}),
        }
    } else {
        json!({"available":null,"message":"VGE requires terminal input and output"})
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "paper_version": env!("CARGO_PKG_VERSION"),
            "sibling": {"path":sibling,"executable":executable},
            "config": {"path":paths.config,"valid":config.is_ok(),"exists":paths.config.exists(),
                "error": config.as_ref().err().map(ToString::to_string)},
            "socket": paths.socket,
            "state_path": paths.state,
            "daemon": {"reachable":daemon.is_ok(),"status":daemon.as_ref().ok(),
                "error":daemon.as_ref().err().map(ToString::to_string)},
            "vge": vge,
        }))?
    );
    Ok(u8::from(!executable || config.is_err() || daemon.is_err()))
}

fn sibling_daemon() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("paperd"))
}

pub(crate) fn login_params(
    provider: &str,
    mode: AuthMode,
    account: Option<&str>,
    key: Option<String>,
) -> Value {
    json!({"provider":provider,"mode":mode,"account":account,"key":key})
}

async fn auth(client: &mut Client, operation: Auth) -> Result<()> {
    let mode = |provider: &str, mode: Option<AuthMode>| {
        mode.unwrap_or(if provider == "openai" {
            AuthMode::ChatgptPlan
        } else {
            AuthMode::ApiKey
        })
    };
    let (method, params) = match operation {
        Auth::Status => ("auth.status", json!({})),
        Auth::Cancel => (
            "auth.cancel",
            json!({"provider":"openai","mode":"chatgpt_plan"}),
        ),
        Auth::Login {
            provider,
            mode: selected,
            account,
        } => {
            paper_core::route::ProviderId::parse(&provider)?;
            let chosen = mode(&provider, selected);
            let key = if matches!(chosen, AuthMode::ApiKey) {
                Some(read_api_key()?)
            } else {
                None
            };
            (
                "auth.login",
                login_params(&provider, chosen, account.as_deref(), key),
            )
        }
        Auth::Logout {
            provider,
            mode: selected,
            account,
        } => {
            let chosen = mode(&provider, selected);
            (
                "auth.logout",
                json!({"provider":provider,"mode":chosen,"account":account}),
            )
        }
    };
    let result = client.call(method, params).await?;
    if let Some(url) = result["authorization_url"].as_str() {
        println!("{url}");
    } else {
        println!("{}", serde_json::to_string_pretty(&result)?);
    }
    Ok(())
}

fn read_api_key() -> Result<String> {
    use std::{
        io::{BufRead, Read, Write},
        os::fd::AsRawFd,
    };
    struct Echo<'a>(&'a std::fs::File, libc::termios);
    impl Drop for Echo<'_> {
        fn drop(&mut self) {
            // SAFETY: the tty is still open and the settings were read from this fd.
            unsafe { libc::tcsetattr(self.0.as_raw_fd(), libc::TCSANOW, &self.1) };
        }
    }
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("A terminal is required to enter an API key")?;
    let mut original = std::mem::MaybeUninit::uninit();
    // SAFETY: tcgetattr initializes the output on success.
    ensure!(
        unsafe { libc::tcgetattr(tty.as_raw_fd(), original.as_mut_ptr()) } == 0,
        "Could not read terminal settings"
    );
    let original = unsafe { original.assume_init() };
    let mut masked = original;
    masked.c_lflag &= !(libc::ECHO | libc::ISIG);
    // SAFETY: the tty settings were read from this fd.
    ensure!(
        unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSAFLUSH, &masked) } == 0,
        "Could not mask API key input"
    );
    let echo = Echo(&tty, original);
    (&tty).write_all(b"API key: ")?;
    let mut key = String::new();
    let result = std::io::BufReader::new((&tty).take(4097)).read_line(&mut key);
    drop(echo);
    (&tty).write_all(b"\n")?;
    result?;
    ensure!(
        key.ends_with('\n'),
        "API key input is incomplete or too long"
    );
    ensure!(!key.contains('\u{3}'), "API key entry interrupted");
    Ok(key.trim_end_matches(['\r', '\n']).to_owned())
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
            let status = start_daemon().await?;
            println!("paperd running (PID {})", status["pid"]);
        }
    }
    Ok(0)
}

pub(crate) async fn start_daemon() -> Result<Value> {
    if let Ok(status) = daemon_status().await {
        return Ok(status);
    }
    let paths = Paths::resolve()?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&paths.state)?;
    let log_path = paths.state.join("paperd.log");
    let log = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(&log_path)?;
    let mut process = tokio::process::Command::new(sibling_daemon()?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .process_group(0)
        .spawn()
        .context("Start the installed sibling paperd")?;
    let mut exit = None;
    timeout(Duration::from_secs(8), async {
        loop {
            if let Ok(status) = daemon_status().await {
                return Ok(status);
            }
            if exit.is_none() {
                exit = process.try_wait()?;
            }
            // A concurrent daemon may own the state lock but still be opening its socket.
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .with_context(|| match exit {
        Some(exit) => format!("paperd exited with {exit}. See {}", log_path.display()),
        None => format!("Timed out waiting for paperd. See {}", log_path.display()),
    })?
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

fn print_usage(value: &Value) {
    for line in usage_lines(value, None, false) {
        println!("{line}");
    }
}

/// Formats an `account.usage` reply for the CLI and the sheet's `/usage`
/// dialog. `current` marks the account selected by the calling session.
pub(crate) fn usage_lines(value: &Value, current: Option<&str>, markdown: bool) -> Vec<String> {
    let accounts = value["accounts"].as_array().cloned().unwrap_or_default();
    if accounts.is_empty() {
        return vec![format!(
            "No token usage recorded in the last {} days",
            value["days"].as_u64().unwrap_or(7)
        )];
    }
    let mut lines = Vec::new();
    for account in accounts {
        let account_start = lines.len();
        let name = account["account"].as_str().unwrap_or("unknown");
        let auth = account["auth"].as_str().unwrap_or("unknown");
        let marker = if current == Some(name) {
            " · current"
        } else {
            ""
        };
        lines.push(if markdown {
            format!(
                "**{}** ({}){marker}",
                markdown_text(name),
                markdown_text(auth)
            )
        } else {
            format!("{name} ({auth}){marker}")
        });
        match account.get("quota").filter(|quota| !quota.is_null()) {
            Some(quota) => {
                let mut parts = Vec::new();
                if let Some(used) = quota["used_percent"].as_f64() {
                    let window = quota["window_minutes"]
                        .as_u64()
                        .map_or_else(String::new, |minutes| format!(" of {minutes}m window"));
                    parts.push(format!("{used:.1}% used{window}"));
                }
                if let Some(reset) = quota["resets_at"].as_i64() {
                    parts.push(format!("resets {}", stamp(reset)));
                }
                if let Some(until) = quota["exhausted_until"].as_i64() {
                    parts.push(format!("paused until {}", stamp(until)));
                }
                if !parts.is_empty() {
                    lines.push(format!("  quota: {}", parts.join(" · ")));
                }
            }
            None if account["auth"].as_str() == Some("chatgpt_plan") => {
                lines.push("  quota: no provider snapshot yet".into())
            }
            None => {}
        }
        if let Some(windows) = account["quota_windows"].as_array() {
            for window in windows {
                let label = window["label"].as_str().unwrap_or("limit");
                let mut parts = Vec::new();
                if let Some(used) = window["used_percent"].as_f64() {
                    parts.push(format!("{used:.1}% used"));
                }
                if let Some(reset) = window["resets_at"].as_i64() {
                    parts.push(format!("resets {}", stamp(reset)));
                }
                if !parts.is_empty() {
                    let label = if markdown {
                        markdown_text(label)
                    } else {
                        label.into()
                    };
                    lines.push(format!("  limit {label}: {}", parts.join(" · ")));
                }
            }
        }
        lines.push(format!(
            "  fresh {} · cached {} · output {} · turns {}",
            compact(account["fresh_input"].as_u64().unwrap_or(0)),
            compact(account["cached_input"].as_u64().unwrap_or(0)),
            compact(account["output"].as_u64().unwrap_or(0)),
            account["turns"].as_i64().unwrap_or(0),
        ));
        if markdown {
            let last = lines.len() - 1;
            for line in &mut lines[account_start..last] {
                line.push_str("  ");
            }
            lines.push(String::new());
        }
        let mut table_row = |cells: [&str; 6]| {
            let [day, model, fresh, cached, output, turns] = cells;
            if markdown {
                lines.push(format!(
                    "| {day} | {model} | {fresh} | {cached} | {output} | {turns} |"
                ));
            } else {
                lines.push(format!(
                    "  {day:<12} {model:<24} {fresh:>8} {cached:>8} {output:>7} {turns:>5}"
                ));
            }
        };
        table_row(["day", "model", "fresh", "cached", "output", "turns"]);
        if markdown {
            table_row(["---"; 6]);
        }
        for row in account["usage"].as_array().into_iter().flatten() {
            let day = row["day"].as_str().unwrap_or("?");
            let model = row["model"].as_str().unwrap_or("?");
            table_row([
                &if markdown {
                    markdown_text(day)
                } else {
                    day.into()
                },
                &if markdown {
                    markdown_text(model)
                } else {
                    model.into()
                },
                &compact(row["fresh_input"].as_u64().unwrap_or(0)),
                &compact(row["cached_input"].as_u64().unwrap_or(0)),
                &compact(row["output"].as_u64().unwrap_or(0)),
                &row["turns"].as_u64().unwrap_or(0).to_string(),
            ]);
        }
        lines.push(String::new());
    }
    lines
}

fn markdown_text(value: &str) -> String {
    let mut escaped = String::new();
    for ch in value.chars() {
        if ch.is_ascii_punctuation() {
            escaped.push('\\');
        }
        escaped.push(if ch.is_control() { ' ' } else { ch });
    }
    escaped
}

pub(crate) fn compact(value: u64) -> String {
    match value {
        0..=999 => value.to_string(),
        1_000..=999_949 => format!("{:.1}k", value as f64 / 1_000.0),
        _ => format!("{:.1}m", value as f64 / 1_000_000.0),
    }
}

fn stamp(epoch: i64) -> String {
    chrono::DateTime::from_timestamp(epoch, 0)
        .map_or_else(|| epoch.to_string(), |at| at.to_rfc3339())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_lines_show_quota_limits_and_mark_the_current_account() {
        let value = json!({"days":7,"accounts":[
            {"account":"acct","auth":"chatgpt_plan",
             "quota":{"used_percent":42.5,"window_minutes":300,"resets_at":1_800_000_000,
                "exhausted_until":null},
             "fresh_input":12_000,"cached_input":3_000,"output":4_500,"turns":3,
             "usage":[{"day":"2026-12-04","model":"openai/gpt-6.1","fresh_input":12_000,
                "cached_input":3_000,"output":4_500,"turns":3}]},
            {"account":"api-key:kimi","auth":"api_key","quota":null,
             "quota_windows":[
                {"label":"5h","used_percent":12.5,"resets_at":1_800_000_000},
                {"label":"7d","used_percent":57.8}
             ],
             "fresh_input":0,"cached_input":0,"output":0,"turns":0,"usage":[]}
        ]});
        let lines = usage_lines(&value, Some("acct"), false);
        assert_eq!(lines[0], "acct (chatgpt_plan) · current");
        assert!(lines[1].contains("42.5% used of 300m window"));
        assert!(lines[1].contains("resets "));
        assert!(lines.iter().any(|line| line.starts_with("  fresh 12.0k")));
        assert!(lines.iter().any(|line| line == "api-key:kimi (api_key)"));
        assert!(lines
            .iter()
            .any(|line| line.starts_with("  limit 5h: 12.5% used · resets ")));
        assert!(lines.iter().any(|line| line == "  limit 7d: 57.8% used"));

        let markdown = usage_lines(&value, Some("acct"), true);
        let source = markdown.join("\n");
        assert!(source.contains("\n\n| day | model | fresh | cached | output | turns |\n"));
        assert!(source.contains("| 12.0k | 3.0k | 4.5k | 3 |"));
        assert_eq!(compact(13_300), "13.3k");
        assert_eq!(compact(11_200_000), "11.2m");
    }

    #[test]
    fn usage_lines_report_an_empty_ledger() {
        let lines = usage_lines(&json!({"days":14,"accounts":[]}), None, false);
        assert_eq!(lines, ["No token usage recorded in the last 14 days"]);
    }
}
