mod fs;
mod shell;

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
        ("fs.read", "Read numbered UTF-8 lines from a file.", json!({"path":path,"start_line":positive,"limit":positive}), &["path"][..]),
        ("fs.write", "Write a UTF-8 file atomically.", json!({"path":path,"content":string}), &["path","content"]),
        ("fs.edit", "Replace a unique exact string in a UTF-8 file.", json!({"path":path,"old_string":string,"new_string":string}), &["path","old_string","new_string"]),
        ("shell.run", "Run a shell command in the working directory. Timeout is in seconds.", json!({"command":string,"timeout":positive}), &["command"]),
    ].into_iter().map(|(name, description, properties, required)| ToolDefinition {
        name, description, parameters: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
    }).collect()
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
        "fs.read" | "fs.write" | "fs.edit" => {
            let name = call.name.clone();
            let cwd = cwd.to_owned();
            let cancel = cancel.clone();
            tokio::task::spawn_blocking(move || fs::run(&name, &cwd, args, &cancel))
                .await
                .unwrap_or_else(|_| ToolResult::failure("internal", "File tool failed", None))
        }
        _ => ToolResult::failure("unknown_tool", "Unknown tool", None),
    }
}
