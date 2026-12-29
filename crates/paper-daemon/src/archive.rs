//! Portable gzip stream: one JSON header, a contiguous journal prefix, then
//! one base64 line per referenced artifact in sorted order. No archive entry
//! supplies an extraction path.
use crate::{session::Session, storage::Stored};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};
use paper_core::{
    artifact::{IMAGE_LIMIT, PLOT_LIMIT},
    event::{Event, Record},
    ids::SessionId,
    notes,
    session::{Draft, Provenance, SessionMeta},
    work::GoalStatus,
};
use paper_session::{
    artifact_path, atomic_write, Catalog, Journal, JournalReader, LEGACY_RECORD_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Mutex,
};

const FORMAT: &str = "paper-session-v1";
const DOCUMENT_LIMIT: u64 = 2 * 1024 * 1024;
const MAX_SIZE: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Header {
    format: String,
    source: SessionId,
    name: String,
    through: u64,
    notes: Option<String>,
    notes_visible: bool,
    draft: Option<Document>,
}

#[derive(Serialize, Deserialize)]
struct Document {
    content: String,
    visible: bool,
    percent: u16,
}

fn regular(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("Open {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "Expected a regular file at {}",
        path.display()
    );
    Ok(file)
}

fn document(path: &Path) -> Result<String> {
    let mut text = String::new();
    regular(path)?
        .take(DOCUMENT_LIMIT + 1)
        .read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= DOCUMENT_LIMIT,
        "{} exceeds 2 MiB",
        path.display()
    );
    Ok(text)
}

fn limit(path: &str) -> u64 {
    if path.starts_with("artifacts/plot_") {
        PLOT_LIMIT as u64
    } else {
        IMAGE_LIMIT
    }
}

pub fn export(
    reader: &JournalReader,
    dir: &Path,
    meta: &SessionMeta,
    path: &Path,
    include_draft: bool,
) -> Result<()> {
    ensure!(path.is_absolute(), "Expected an absolute export path");
    ensure!(
        !path.try_exists()?,
        "Destination already exists: {}",
        path.display()
    );
    let draft = if include_draft {
        let config = Draft::load(dir)?.context("No active draft to include")?;
        Some(Document {
            content: document(&config.path)?,
            visible: config.visible,
            percent: config.percent,
        })
    } else {
        None
    };
    let notes_path = dir.join(notes::FILE);
    let header = Header {
        format: FORMAT.into(),
        source: meta.id.clone(),
        name: meta.name.clone(),
        through: reader.watermark(),
        notes: notes_path
            .try_exists()?
            .then(|| document(&notes_path))
            .transpose()?,
        notes_visible: dir.join("notes.visible").exists(),
        draft,
    };
    let parent = path.parent().context("Missing export directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    let mut out = GzEncoder::new(BufWriter::new(tmp.as_file_mut()), Compression::fast());
    let mut size = 0u64;
    let mut line = |bytes: &[u8]| -> Result<()> {
        size += bytes.len() as u64 + 1;
        ensure!(
            size <= MAX_SIZE && bytes.len() < LEGACY_RECORD_BYTES,
            "Session exceeds archive limits"
        );
        out.write_all(bytes)?;
        out.write_all(b"\n")?;
        Ok(())
    };
    line(&serde_json::to_vec(&header)?)?;
    let mut artifacts = BTreeSet::new();
    let mut after = 0;
    while after < header.through {
        for mut record in reader.page(after, header.through, LEGACY_RECORD_BYTES)? {
            after = record.seq;
            record.hide_provider_state();
            artifacts.extend(artifact_path(&record));
            line(&serde_json::to_vec(&record)?)?;
        }
    }
    for key in artifacts {
        let mut bytes = Vec::new();
        regular(&dir.join(&key))?
            .take(limit(&key) + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= limit(&key),
            "Oversized artifact {key}"
        );
        line(STANDARD.encode(bytes).as_bytes())?;
    }
    out.finish()?.flush()?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn import(
    path: &Path,
    cwd: &Path,
    name: Option<String>,
    state: &Path,
    catalog: &Mutex<Catalog>,
) -> Result<Value> {
    ensure!(
        path.is_absolute() && cwd.is_absolute() && cwd.is_dir(),
        "Expected a session file and a local working directory"
    );
    let cwd = cwd.canonicalize()?;
    let cwd = cwd.to_str().context("Working directory must be UTF-8")?;
    let decoder = GzDecoder::new(BufReader::new(regular(path)?));
    let mut input = BufReader::new(decoder.take(MAX_SIZE + 1));
    let mut bytes = Vec::new();
    let mut line = |bytes: &mut Vec<u8>| -> Result<()> {
        bytes.clear();
        (&mut input)
            .take(LEGACY_RECORD_BYTES as u64)
            .read_until(b'\n', bytes)?;
        ensure!(
            bytes.pop() == Some(b'\n'),
            "Truncated or oversized session archive entry"
        );
        Ok(())
    };
    line(&mut bytes).context("Read Paper archive")?;
    let header: Header = serde_json::from_slice(&bytes).context("Invalid Paper archive header")?;
    ensure!(
        header.format == FORMAT && header.through > 0,
        "Unsupported or empty Paper archive"
    );
    let id = SessionId::fresh();
    let stage = tempfile::Builder::new()
        .prefix(".import-")
        .tempdir_in(state)?;
    let mut journal = Journal::create(stage.path(), id.clone())?;
    let mut artifacts = BTreeSet::new();
    for seq in 1..=header.through {
        line(&mut bytes)?;
        let mut record: Record =
            serde_json::from_slice(&bytes).with_context(|| format!("Invalid record {seq}"))?;
        ensure!(
            record.session_id == header.source,
            "Mixed session IDs in archive"
        );
        record.hide_provider_state();
        if let Event::SessionCreated { cwd: old, .. } = &mut record.event {
            *old = cwd.to_owned();
        }
        artifacts.extend(artifact_path(&record));
        journal.import_record(record)?;
    }
    let dir = journal.directory();
    if !artifacts.is_empty() {
        fs::create_dir(dir.join("artifacts"))?;
    }
    for key in artifacts {
        line(&mut bytes)?;
        let data = STANDARD.decode(&bytes)?;
        ensure!(data.len() as u64 <= limit(&key), "Oversized artifact {key}");
        atomic_write(&dir.join(key), &data)?;
    }
    // Read through the gzip trailer, checking its checksum before publication.
    ensure!(
        input.fill_buf()?.is_empty() && input.get_ref().limit() > 0,
        "Unexpected data or oversized archive"
    );
    ensure!(
        input
            .into_inner()
            .into_inner()
            .into_inner()
            .fill_buf()?
            .is_empty(),
        "Trailing data after archive"
    );
    if let Some(notes) = header.notes {
        ensure!(notes.len() as u64 <= DOCUMENT_LIMIT, "Oversized notes");
        atomic_write(&dir.join(notes::FILE), notes.as_bytes())?;
        if header.notes_visible {
            atomic_write(&dir.join("notes.visible"), b"")?;
        }
    }
    if let Some(doc) = header.draft {
        ensure!(
            doc.content.len() as u64 <= DOCUMENT_LIMIT && (25..=75).contains(&doc.percent),
            "Invalid draft"
        );
        atomic_write(&dir.join("draft.md"), doc.content.as_bytes())?;
        Draft {
            path: state.join("sessions").join(&id.0).join("draft.md"),
            visible: doc.visible,
            percent: doc.percent,
        }
        .save(dir)?;
    }
    let mut copy = Stored::read(journal)?;
    if let Some(mut goal) = copy
        .goal()
        .filter(|g| g.status == GoalStatus::Active)
        .cloned()
    {
        goal.status = GoalStatus::Cleared;
        let record = copy.journal.append(None, Event::GoalChanged(goal))?;
        copy.record(&record)?;
    }
    let mut title = name.unwrap_or(header.name);
    ensure!(
        !title.trim().is_empty() && title.len() <= 256 && !title.chars().any(char::is_control),
        "Invalid session name"
    );
    if title == header.source.0 {
        title = id.0.clone();
    }
    let catalog_guard = catalog.lock().expect("catalog");
    if !catalog_guard.lookup(&title)?.is_empty() {
        title.truncate(title.floor_char_boundary(230));
        title.push_str(&format!(" (imported {})", &id.0[4..12]));
    }
    drop(catalog_guard);
    let provenance = Provenance {
        source_id: header.source,
        through_seq: header.through,
    };
    Ok(Session::publish_copy(
        copy,
        provenance,
        title,
        state,
        catalog,
        "The export was taken during an unfinished turn.",
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use paper_core::{
        event::{OpenAiReplay, Status},
        ids::{GoalId, ToolCallId, TurnId},
        monitor::MonitorStatus,
        tool::ToolResult,
        work::Goal,
    };
    use serde_json::json;

    #[test]
    fn snapshot_is_bounded_and_import_is_inert() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path();
        let catalog = Mutex::new(Catalog::open(state)?);
        let mut journal = Journal::create(state, SessionId::fresh())?;
        journal.append(
            None,
            Event::SessionCreated {
                cwd: "/old".into(),
                model: "deepseek-flash".into(),
                route: None,
            },
        )?;
        journal.append(
            None,
            Event::GoalChanged(Goal {
                version: 1,
                id: GoalId("goal".into()),
                text: "pending work".into(),
                token_budget: None,
                tokens_used: 0,
                estimated_tokens: 0,
                status: GoalStatus::Active,
            }),
        )?;
        journal.append(None,Event::MonitorChanged(serde_json::from_value(json!({
            "version":1,"id":"task","name":"running","status":"running","dropped_bytes":0,"dropped_lines":0
        }))?))?;
        let turn = Some(TurnId::fresh());
        journal.append(
            turn.clone(),
            Event::PromptAccepted {
                submission_id: "one".into(),
                text: "Unfinished".into(),
            },
        )?;
        journal.append(
            turn.clone(),
            Event::OpenAiReplay {
                replay: Some(OpenAiReplay {
                    version: 1,
                    model: "test".into(),
                    plan: false,
                    account: None,
                    items: vec![json!("private-replay")],
                }),
            },
        )?;
        let key = "plot_0123456789abcdef";
        journal.append(
            turn.clone(),
            Event::ToolCompleted {
                call_id: ToolCallId("test".into()),
                name: "vplot".into(),
                result: ToolResult::success(json!({"id":key})),
            },
        )?;
        let plot = "artifacts/plot_0123456789abcdef";
        fs::create_dir(journal.directory().join("artifacts"))?;
        fs::write(journal.directory().join(plot), "plot().axes();")?;
        journal.append(
            turn.clone(),
            Event::TextDelta {
                text: "x".repeat(1_100_000),
            },
        )?;
        let reader = journal.reader();
        journal.append(
            turn,
            Event::TextDelta {
                text: "after snapshot".into(),
            },
        )?;
        let original = Stored::read(journal)?;
        let file = state.join("copy.paper");
        export(
            &reader,
            original.journal.directory(),
            &original.meta,
            &file,
            false,
        )?;
        let mut body = String::new();
        GzDecoder::new(BufReader::new(File::open(&file)?)).read_to_string(&mut body)?;
        assert!(!body.contains("private-replay") && !body.contains("after snapshot"));
        let response = import(&file, state, Some("travel".into()), state, &catalog)?;
        let id: SessionId = serde_json::from_value(response["session_id"].clone())?;
        let copy = Stored::load(state, id, None)?;
        assert_eq!(copy.meta.status, Status::Idle);
        assert_eq!(copy.meta.name, "travel");
        assert_eq!(copy.goal().unwrap().status, GoalStatus::Cleared);
        assert_eq!(copy.tasks()[0].status, MonitorStatus::Interrupted);
        assert_eq!(
            fs::read_to_string(copy.journal.directory().join(plot))?,
            "plot().axes();"
        );
        assert_eq!(original.goal().unwrap().status, GoalStatus::Active);
        assert_eq!(original.tasks()[0].status, MonitorStatus::Running);
        Ok(())
    }
}
