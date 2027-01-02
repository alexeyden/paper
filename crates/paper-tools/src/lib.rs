mod fs;
pub mod monitor;
mod shell;
mod web;
pub use web::WebTools;

use paper_core::tool::{ToolCall, ToolDefinition, ToolResult};
use serde::{de::DeserializeOwned, Deserialize, Deserializer};
use serde_json::{json, Value};
use std::{ffi::OsStr, path::Path};
use tokio_util::sync::CancellationToken;

pub fn definitions() -> Vec<ToolDefinition> {
    let path = json!({"type":"string"});
    let string = json!({"type":"string"});
    let positive = json!({"type":"integer","minimum":1});
    [
        ("view_image", "Inspect a local PNG, JPEG or WebP image. Use an absolute path or a path relative to the session working directory. Reopen images from previous turns when needed.", json!({"path":path}), &["path"][..]),
        ("fs.read", "Read numbered UTF-8 lines from a file as \"number<TAB>text\" lines.", json!({"path":path,"start_line":positive,"limit":positive}), &["path"][..]),
        ("fs.list", "List names in a directory grouped by kind. Defaults to the working directory.", json!({"path":path}), &[]),
        ("fs.glob", "Find paths by glob, relative to the base directory. Recursive ** is supported. Directories end with a slash. Symlinks are not followed.", json!({"path":path,"pattern":string}), &["pattern"]),
        ("fs.grep", "Find a case-sensitive literal in UTF-8 files. Results are grouped by file with full lines. Paths are relative to the base. Binary files and symlinks are skipped.", json!({"path":path,"query":string}), &["query"]),
        ("web.fetch", "Fetch an HTTP(S) document and return readable Markdown and its final URL.", json!({"url":string}), &["url"]),
        ("web.search", "Search the configured web backend and return titles, snippets and URLs.", json!({"query":string}), &["query"]),
        ("notes.read", "Read the current session’s Markdown notes. Separate from the draft and shared project memory.", json!({}), &[]),
        ("notes.edit", "Update session notes. Replace one unique old_string with new_string. Use an empty old_string to append a new line. Preserve user entries. Only start notes when requested.", json!({"old_string":string,"new_string":string}), &["old_string","new_string"]),
        ("vplot", "Validate one JavaScript plot in the sandbox. Send raw JavaScript without fences. Fix errors and retry, then copy the returned markdown into your reply or active draft.", json!({"source":string}), &["source"]),
        ("fs.write", "Write a UTF-8 file atomically.", json!({"path":path,"content":string}), &["path","content"]),
        ("fs.edit", "Replace a unique exact string in a UTF-8 file.", json!({"path":path,"old_string":string,"new_string":string}), &["path","old_string","new_string"]),
        ("ask_user", "Ask one to three questions. Optionally supply an absolute RFC 3339 deadline.", json!({"deadline":string,"questions":{"type":"array","minItems":1,"maxItems":3,"items":{"type":"object","properties":{"prompt":string,"kind":{"type":"string","enum":["single_choice","multi_select","free_text"]},"choices":{"type":"array","items":string}},"required":["prompt","kind"],"additionalProperties":false}}}), &["questions"]),
        ("agent.list","Discover sessions and live claims.",json!({"name":string,"repo":string,"cwd":string,"status":string,"parent":string,"after":string,"limit":positive}),&[]),
        ("agent.send","Send a threaded peer message.",json!({"to":string,"summary":string,"body":string,"replyTo":string,"paths":{"type":"array","items":string}}),&["to","summary","body"]),
        ("agent.claim","Publish advisory path ownership.",json!({"path":string,"kind":{"type":"string","enum":["file","directory"]},"mode":string}),&["path"]),
        ("agent.release","Release your claim by ID.",json!({"id":string}),&["id"]),
        ("agent.spawn","Delegate a task to a child session. Paper manages the child budget and reserves a final report round.",json!({"prompt":string,"cwd":string,"model":string,"task_class":{"type":"string","enum":["bulk","reasoning","planning_review","low_cost","long_context"]},"tools":{"type":"array","items":string},"siblings":{"type":"boolean"}}),&["prompt"]),
        ("agent.wait","Subscribe to peer completion. After registration, end your turn. Paper wakes you when the peer finishes.",json!({"to":string}),&["to"]),
        ("schedule.create", "Start a turn when the clock is the trigger: use five-field cron for recurring work or an absolute RFC 3339 time for a one-time reminder. For example, schedule a 17:00 status report if it is due even while a download is running. To continue when a download finishes, use shell.monitor and wait for its automatic notification.", json!({"kind":{"type":"string","enum":["cron","once"]},"cron":string,"at":string,"timezone":string,"catch_up":{"type":"boolean"},"prompt":string}), &["kind","prompt"]),
        ("schedule.list", "List this session's upcoming schedules.", json!({}), &[]),
        ("schedule.delete", "Delete a schedule by ID.", json!({"id":string}), &["id"]),
        ("todo.write", "Replace the current checklist with stable item IDs.", json!({"items":{"type":"array","items":{"type":"object","properties":{"id":string,"text":string,"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["id","text","status"],"additionalProperties":false}}}), &["items"]),
        ("todo.update", "Update one checklist item by ID.", json!({"id":string,"text":string,"status":{"type":"string","enum":["pending","in_progress","completed"]}}), &["id"]),
        ("todo.list", "Read the current checklist.", json!({}), &[]),
        ("session.info", "Read session metadata and current goal usage.", json!({}), &[]),
        ("session.goal", "Read, set, complete or clear the goal. Set requires text and accepts a positive token budget.", json!({"action":{"type":"string","enum":["get","set","complete","clear"]},"text":string,"token_budget":positive}), &["action"]),
        ("schedule.wake", "Requires an active goal. Replace that goal’s next timed wake with an absolute RFC 3339 time. A monitor already wakes its owning session on completion, including sessions without a goal.", json!({"at":string,"prompt":string}), &["at","prompt"]),
        ("shell.monitor", "Start, list, inspect or cancel a background task. Start requires a name and one shell command or WebSocket URL. A monitored command can emit PAPER_PROGRESS followed by JSON with bytes and an optional total. Use progress to report observed bytes. By default a command wakes this session on exit with its outcome. When further work depends on that outcome, end your turn and wait for the notification. No polling or scheduled wake is needed. Use completion=signal for a long-lived watcher that emits PAPER_COMPLETE followed by JSON with ok (boolean) and optional detail. WebSocket watchers default to signal. Optional positive max_runtime_secs includes retries. inactivity_timeout_secs resets on subprocess output, WebSocket data messages, or advancing progress. The first limit reached stops the task.", json!({"action":{"type":"string","enum":["start","list","tasks","inspect","progress","cancel"]},"id":string,"name":string,"command":string,"url":string,"retry":{"type":"boolean"},"max_runtime_secs":positive,"inactivity_timeout_secs":positive,"bytes":{"type":"integer","minimum":0},"total":positive,"completion":{"type":"string","enum":["exit","signal"]}}), &["action"]),
        ("shell.run", "Run a shell command in the working directory. Timeout is in seconds.", json!({"command":string,"timeout":positive}), &["command"]),
    ].into_iter().map(|(name, description, properties, required)| definition(name, description, properties, required)).collect()
}

pub fn memory_definitions() -> [ToolDefinition; 2] {
    [
        definition(
            "memory.read",
            "Read a saved decision for this Git repository by its ID from the memory index.",
            json!({"id":{"type":"integer","minimum":1}}),
            &["id"],
        ),
        definition(
            "memory.save",
            "Save a durable decision, convention or preference established by the user for future sessions in this Git repository. Keep it concise. Exclude credentials, transient task state and unverified assumptions.",
            json!({"text":{"type":"string"}}),
            &["text"],
        ),
    ]
}

pub fn skill_definitions() -> [ToolDefinition; 2] {
    let string = json!({"type":"string"});
    let positive = json!({"type":"integer","minimum":1});
    [
        definition(
            "skill.load",
            "Load the instructions for a discovered skill by name.",
            json!({"name":string}),
            &["name"],
        ),
        definition(
            "skill.read",
            "Read a supporting file relative to a skill's directory.",
            json!({"name":string,"path":string,"start_line":positive,"limit":positive}),
            &["name", "path"],
        ),
    ]
}

fn definition(
    name: &'static str,
    description: &'static str,
    properties: Value,
    required: &[&str],
) -> ToolDefinition {
    ToolDefinition {
        name,
        description,
        parameters: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
    }
}

fn arguments<T: DeserializeOwned>(value: Value) -> Result<T, ToolResult> {
    if !value.is_object() {
        return Err(invalid("expected a JSON object"));
    }
    serde_json::from_value(value).map_err(|e| invalid(e.to_string()))
}

fn optional_arg<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn invalid(message: impl Into<String>) -> ToolResult {
    ToolResult::failure("invalid_arguments", message, None)
}

fn cancelled() -> ToolResult {
    ToolResult::failure("cancelled", "Tool was cancelled", None)
}

pub async fn dispatch(
    call: &ToolCall,
    cwd: &Path,
    cancel: &CancellationToken,
    shell_path: Option<&OsStr>,
) -> ToolResult {
    if cancel.is_cancelled() {
        return cancelled();
    }
    let args = match serde_json::from_str::<Value>(&call.arguments) {
        Ok(value) => value,
        Err(_) => return invalid("expected a valid JSON object"),
    };
    match call.name.as_str() {
        "shell.run" => match arguments(args) {
            Ok(args) => shell::run(cwd, args, cancel, shell_path).await,
            Err(result) => result,
        },
        "fs.read" | "fs.write" | "fs.edit" | "fs.list" | "fs.glob" | "fs.grep" => {
            let name = call.name.clone();
            let cwd = cwd.to_owned();
            let deadline = matches!(name.as_str(), "fs.list" | "fs.glob" | "fs.grep")
                .then_some(std::time::Duration::from_secs(15));
            let search_cancel = cancel.child_token();
            let worker_cancel = search_cancel.clone();
            let worker =
                tokio::task::spawn_blocking(move || fs::run(&name, &cwd, args, &worker_cancel));
            let result = if let Some(deadline) = deadline {
                match tokio::time::timeout(deadline, worker).await {
                    Ok(result) => result,
                    Err(_) => {
                        search_cancel.cancel();
                        return ToolResult::failure("timeout", "File search timed out", None);
                    }
                }
            } else {
                worker.await
            };
            result.unwrap_or_else(|_| ToolResult::failure("internal", "File tool failed", None))
        }
        _ => ToolResult::failure("unknown_tool", "Unknown tool", None),
    }
}

pub fn is_session_tool(name: &str) -> bool {
    matches!(
        name,
        "agent.list"
            | "agent.send"
            | "agent.spawn"
            | "agent.wait"
            | "agent.claim"
            | "agent.release"
            | "schedule.create"
            | "schedule.list"
            | "schedule.delete"
            | "schedule.wake"
            | "todo.write"
            | "todo.update"
            | "todo.list"
            | "session.info"
            | "session.goal"
            | "shell.monitor"
    )
}

pub fn is_read_only(name: &str) -> bool {
    matches!(
        name,
        "fs.read"
            | "fs.list"
            | "fs.glob"
            | "fs.grep"
            | "web.fetch"
            | "web.search"
            | "skill.load"
            | "skill.read"
            | "memory.read"
    )
}
