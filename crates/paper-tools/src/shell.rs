use crate::{cancelled, invalid};
use paper_core::tool::ToolResult;
use serde::Deserialize;
use serde_json::json;
use std::{ffi::OsStr, io, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};
use tokio_util::sync::CancellationToken;

const OUTPUT_CHARS: usize = 30_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    command: String,
    #[serde(default, deserialize_with = "crate::optional_arg")]
    timeout: Option<u64>,
}

pub(super) async fn run(
    cwd: &Path,
    args: Args,
    cancel: &CancellationToken,
    shell_path: Option<&OsStr>,
) -> ToolResult {
    let seconds = args.timeout.unwrap_or(120);
    if args.command.trim().is_empty() || args.command.contains('\0') || seconds == 0 {
        return invalid("command must be nonempty and timeout must be positive");
    }
    let Some(deadline) = tokio::time::Instant::now().checked_add(Duration::from_secs(seconds))
    else {
        return invalid("timeout is too large");
    };
    if cancel.is_cancelled() {
        return cancelled();
    }
    let mut command = command(cwd, &args.command, shell_path);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return ToolResult::failure("spawn_error", e.to_string(), None),
    };
    let group = child.id().expect("running child has a PID") as libc::pid_t;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut out = Capture::default();
    let mut err = Capture::default();
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(("cancelled", "Command was cancelled".to_owned())),
        _ = tokio::time::sleep_until(deadline) => Err(("timeout", "Command timed out".to_owned())),
        result = async {
            // Drain both pipes before reaping the leader. Its PID stays reserved while
            // descendants keep the pipes open.
            tokio::try_join!(out.drain(&mut stdout), err.drain(&mut stderr))?;
            child.wait().await
        } => result.map_err(|e| ("io_error", e.to_string())),
    };
    if outcome.is_err() {
        // SAFETY: a negative PID targets the process group created for this child.
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
        let _ = child.wait().await;
    }
    let stdout = out.text();
    let used = stdout.chars().count();
    let stderr_full = err.text();
    let stderr: String = stderr_full.chars().take(OUTPUT_CHARS - used).collect();
    let status = outcome.as_ref().ok();
    let data = json!({
        "exit_code": status.and_then(|status| status.code()),
        "stdout": stdout, "stderr": stderr,
        "truncated": out.truncated || err.truncated || stderr.len() < stderr_full.len(),
    });
    match outcome {
        Ok(status) if status.success() => ToolResult::success(data),
        Ok(status) => ToolResult::failure("nonzero_exit", status.to_string(), Some(data)),
        Err((code, message)) => ToolResult::failure(code, message, Some(data)),
    }
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Capture {
    async fn drain(&mut self, pipe: &mut (impl AsyncRead + Unpin)) -> io::Result<()> {
        let mut buffer = [0; 8192];
        loop {
            let count = pipe.read(&mut buffer).await?;
            if count == 0 {
                return Ok(());
            }
            let keep = count.min(4 * OUTPUT_CHARS - self.bytes.len());
            self.bytes.extend_from_slice(&buffer[..keep]);
            self.truncated |= keep < count;
        }
    }

    fn text(&mut self) -> String {
        let decoded = String::from_utf8_lossy(&self.bytes);
        let text: String = decoded.chars().take(OUTPUT_CHARS).collect();
        self.truncated |= text.len() < decoded.len();
        text
    }
}

pub(super) fn command(cwd: &Path, script: &str, shell_path: Option<&OsStr>) -> Command {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(script)
        .current_dir(cwd)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    command
        .env(
            "PATH",
            shell_path
                .filter(|path| !path.is_empty())
                .unwrap_or_else(|| OsStr::new("/usr/local/bin:/usr/bin:/bin")),
        )
        .env("LANG", "C.UTF-8");
    command
}
