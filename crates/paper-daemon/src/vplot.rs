use anyhow::{bail, ensure, Context, Result};
use paper_core::{
    artifact::{plot_path, read_plot, PLOT_LIMIT},
    tool::{ToolCall, ToolResult},
};
use pulldown_cmark::{Event, Parser, Tag};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, process::Command};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    source: String,
}

pub async fn validate(call: &ToolCall, session: &Path) -> ToolResult {
    let source = match serde_json::from_str::<Args>(&call.arguments) {
        Ok(args) if args.source.len() <= PLOT_LIMIT => args.source,
        Ok(_) => return ToolResult::failure("invalid_arguments", "Source exceeds 64 KiB", None),
        Err(e) => return ToolResult::failure("invalid_arguments", e.to_string(), None),
    };
    let mut report = match tokio::time::timeout(Duration::from_secs(5), check(&source)).await {
        Ok(Ok(report)) => report,
        Ok(Err(e)) => return ToolResult::failure("vplot_unavailable", format!("{e:#}"), None),
        Err(_) => return ToolResult::failure("timeout", "vplot validation timed out", None),
    };
    if report["valid"] != true {
        let message = report["error"].as_str().unwrap_or("Invalid plot");
        return ToolResult::failure(
            "invalid_plot",
            message.chars().take(1200).collect::<String>(),
            None,
        );
    }
    let dir = session.to_owned();
    let id = match tokio::task::spawn_blocking(move || store(&dir, &source)).await {
        Ok(Ok(id)) => id,
        _ => return ToolResult::failure("storage_error", "Could not save validated plot", None),
    };
    report["markdown"] = json!(format!("![Plot](vplot:{id})"));
    report["id"] = json!(id);
    if let Some(warnings) = report["warnings"].as_array_mut() {
        warnings.truncate(8);
    }
    ToolResult::success(report)
}

async fn check(source: &str) -> Result<Value> {
    let mut child = Command::new(std::env::current_exe()?.with_file_name("vplot"))
        .args(["--sandbox", "--validate", "--json"])
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("start vplot beside paperd")?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .await?;
    let output = child.wait_with_output().await?;
    let report: Value = serde_json::from_slice(&output.stdout).context("invalid vplot response")?;
    ensure!(
        report["valid"].as_bool() == Some(output.status.success()),
        "unexpected vplot status"
    );
    Ok(report)
}

fn store(session: &Path, source: &str) -> Result<String> {
    use std::os::unix::fs::DirBuilderExt;
    let digest = ring::digest::digest(&ring::digest::SHA256, source.as_bytes());
    let id = format!(
        "plot_{}",
        digest.as_ref()[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let file = session.join(plot_path(&id).unwrap());
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(session.join("artifacts"))?;
    if file.exists() {
        ensure!(read_plot(session, &id)? == source, "plot ID collision");
    } else {
        paper_session::atomic_write(&file, source.as_bytes())?;
    }
    Ok(id)
}

pub fn expand(call: &ToolCall, cwd: &Path, draft: &Path, session: &Path) -> Result<ToolCall> {
    let mut args: Value = serde_json::from_str(&call.arguments)?;
    let path = cwd.join(args["path"].as_str().context("missing path")?);
    if path != draft && path.canonicalize().ok().as_deref() != Some(draft) {
        return Ok(call.clone());
    }
    let field = if call.name == "fs.write" {
        "content"
    } else {
        "new_string"
    };
    let text = args[field].as_str().context("missing draft content")?;
    args[field] = Value::String(expand_markdown(text, session)?);
    Ok(ToolCall {
        arguments: args.to_string(),
        ..call.clone()
    })
}

fn expand_markdown(text: &str, session: &Path) -> Result<String> {
    let mut out = String::new();
    let mut start = 0;
    for (event, range) in Parser::new(text).into_offset_iter() {
        let Event::Start(Tag::Image { dest_url, .. }) = event else {
            continue;
        };
        let Some(id) = dest_url.strip_prefix("vplot:") else {
            continue;
        };
        let before = text[..range.start].rsplit('\n').next().unwrap();
        let after = text[range.end..].split('\n').next().unwrap();
        if !before.trim().is_empty() || !after.trim().is_empty() {
            bail!("Place each vplot image on its own line in the draft");
        }
        let source = read_plot(session, id)
            .context("Unknown plot ID. Call vplot and use its returned markdown")?;
        // Never allow a literal fence in JavaScript to end the block.
        let longest = source.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(3.max(longest + 1));
        out.push_str(&text[start..range.start]);
        out.push_str(&fence);
        out.push_str("vplot\n");
        out.push_str(&source);
        if !source.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&fence);
        start = range.end;
        ensure!(
            out.len() + text.len() - start <= 2 * 1024 * 1024,
            "Expanded draft exceeds 2 MiB"
        );
    }
    out.push_str(&text[start..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_expands_only_real_images_in_the_active_draft() {
        let session = tempfile::tempdir().unwrap();
        let dir = session.path();
        let source = "plot().text([0,0],'```');";
        let id = store(dir, source).unwrap();
        let link = format!("![Label](vplot:{id})");
        let text = format!("`{link}`\n\n{link}\n\n```md\n{link}\n```");
        let call = ToolCall {
            id: paper_core::ids::ToolCallId("edit".into()),
            name: "fs.edit".into(),
            arguments: json!({"path":"a.md","old_string":link,"new_string":text}).to_string(),
        };
        let expanded = expand(&call, dir, &dir.join("a.md"), dir).unwrap();
        let args: Value = serde_json::from_str(&expanded.arguments).unwrap();
        assert_eq!(args["old_string"], link);
        assert_eq!(
            args["new_string"],
            format!("`{link}`\n\n````vplot\n{source}\n````\n\n```md\n{link}\n```")
        );
        assert_eq!(
            expand(&call, dir, &dir.join("other.md"), dir)
                .unwrap()
                .arguments,
            call.arguments
        );
        assert!(expand_markdown("![Bad](vplot:../draft.json)", dir).is_err());
        assert!(expand_markdown("![Missing](vplot:plot_0000000000000000)", dir).is_err());
        assert!(expand_markdown(&format!("Inline {link}"), dir).is_err());
    }
}
