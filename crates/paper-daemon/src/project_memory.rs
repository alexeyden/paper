use crate::{redact::Redactor, session::storage_error};
use paper_core::rpc::RpcError;
use paper_session::Catalog;
use std::path::Path;

pub(crate) fn save(
    catalog: &Catalog,
    redactor: &Redactor,
    repo: &Path,
    text: &str,
) -> Result<i64, RpcError> {
    let text = text.trim();
    if text.is_empty() || text.len() > 512 {
        return Err(RpcError::new(-32602, "Enter a project note of 1–512 bytes"));
    }
    let text = redactor.text(text);
    if text.len() > 512 {
        return Err(RpcError::new(
            -32602,
            "Redacted project note exceeds 512 bytes",
        ));
    }
    catalog
        .remember_project(repo, &text)
        .map_err(storage_error)?
        .ok_or_else(|| {
            RpcError::new(
                -32602,
                "Project memory holds up to 32 notes. Remove a note with /forget ID.",
            )
        })
}

pub(crate) fn index(notes: Vec<(i64, String)>) -> String {
    let mut index = String::new();
    for (id, text) in notes {
        let preview = text
            .split_whitespace()
            .take(4)
            .collect::<Vec<_>>()
            .join(" ");
        let preview: String = preview.chars().take(48).collect();
        let preview = serde_json::Value::String(preview);
        index.push_str(&format!("\n#{id} {preview}"));
    }
    index
}
