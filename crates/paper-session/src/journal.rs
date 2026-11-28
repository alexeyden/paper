use chrono::Utc;
use paper_core::{
    event::{Event, Record},
    ids::{SessionId, TurnId},
};
use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub struct Journal {
    path: PathBuf,
    id: SessionId,
    writer: File,
    seq: u64,
    failed: bool,
}

impl Journal {
    pub fn create(state: &Path, id: SessionId) -> io::Result<Self> {
        if id.0.is_empty()
            || !id
                .0
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid session ID",
            ));
        }
        let sessions = state.join("sessions");
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&sessions)?;
        let directory = sessions.join(&id.0);
        DirBuilder::new().mode(0o700).create(&directory)?;
        let path = directory.join("events.jsonl");
        let writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok(Self {
            path,
            id,
            writer,
            seq: 0,
            failed: false,
        })
    }

    pub fn append(&mut self, turn_id: Option<TurnId>, event: Event) -> io::Result<Record> {
        if self.failed {
            return Err(io::Error::other("journal previously failed"));
        }
        let record = Record {
            v: 1,
            session_id: self.id.clone(),
            seq: self.seq + 1,
            at: Utc::now(),
            turn_id,
            event,
        };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        if let Err(error) = self
            .writer
            .write_all(&line)
            .and_then(|()| self.writer.flush())
        {
            self.failed = true;
            return Err(error);
        }
        self.seq = record.seq;
        Ok(record)
    }

    pub fn watermark(&self) -> u64 {
        self.seq
    }

    pub fn read_after(&self, seq: u64) -> io::Result<Vec<Record>> {
        Self::read_path_after(&self.path, seq)
    }

    pub fn read_path_after(path: &Path, seq: u64) -> io::Result<Vec<Record>> {
        let mut records = Vec::new();
        let mut line = String::new();
        let mut reader = BufReader::new(File::open(path)?);
        while reader.read_line(&mut line)? != 0 {
            if !line.ends_with('\n') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incomplete journal record",
                ));
            }
            let record: Record = serde_json::from_str(&line)?;
            if record.seq > seq {
                records.push(record);
            }
            line.clear();
        }
        Ok(records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_write_does_not_advance_the_watermark() {
        let directory = tempfile::tempdir().unwrap();
        let mut journal =
            Journal::create(directory.path(), SessionId("ses_failed".into())).unwrap();
        journal.writer = OpenOptions::new().write(true).open("/dev/full").unwrap();
        assert!(journal.append(None, Event::TurnStarted {}).is_err());
        assert_eq!(journal.watermark(), 0);
        journal.writer = OpenOptions::new().append(true).open(&journal.path).unwrap();
        assert!(journal.append(None, Event::TurnStarted {}).is_err());
        assert!(journal.read_after(0).unwrap().is_empty());
    }
}
