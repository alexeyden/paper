//! A session's Markdown notebook is independent of its workspace draft.
use anyhow::{ensure, Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub const FILE: &str = "notes.md";
pub const LIMIT: usize = 32 * 1024;

pub fn create(dir: &Path) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(FILE))?;
    Ok(())
}

// Lock a separate inode so an atomic save in the editor cannot lose the lock.
pub fn lock(dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("notes.lock"))?;
    file.try_lock()
        .context("Notes are being edited. Try again after the editor closes")?;
    Ok(file)
}

pub fn read(dir: &Path) -> Result<Option<String>> {
    let file = match File::open(dir.join(FILE)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut text = String::new();
    file.take(LIMIT as u64 + 1).read_to_string(&mut text)?;
    ensure!(
        text.len() <= LIMIT,
        "Notes exceed 32 KiB. Shorten them with /notes edit"
    );
    Ok(Some(text))
}

pub fn edit(dir: &Path, old: &str, new: &str) -> Result<()> {
    let _lock = lock(dir)?;
    let mut text = read(dir)?.unwrap_or_default();
    if old.is_empty() {
        ensure!(!new.trim().is_empty(), "Nothing to append");
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(new);
    } else {
        let start = text
            .find(old)
            .context("Text not found. Read the current notes and retry")?;
        let next = start + old.chars().next().unwrap().len_utf8();
        ensure!(
            !text[next..].contains(old),
            "Ambiguous match. Include more surrounding text"
        );
        text.replace_range(start..start + old.len(), new);
    }
    ensure!(text.len() <= LIMIT, "Keep notes under 32 KiB");
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(dir.join(FILE))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edits_preserve_other_entries_and_reject_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert_eq!(read(d).unwrap(), None);
        edit(d, "", "Тест\n- [ ] A").unwrap();
        edit(d, "", "- [ ] B").unwrap();
        assert!(edit(d, "[ ]", "[x]").is_err());
        edit(d, "[ ] B", "[x] B").unwrap();
        assert!(edit(d, "[ ] B", "oops").is_err());
        assert!(edit(d, "", &"x".repeat(LIMIT)).is_err());
        let _lock = lock(d).unwrap();
        assert!(edit(d, "", "another line").is_err());
        assert_eq!(read(d).unwrap().unwrap(), "Тест\n- [ ] A\n- [x] B");
    }
}
