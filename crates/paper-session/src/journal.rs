use chrono::Utc;
use paper_core::{
    event::{Event, Record},
    ids::{SessionId, TurnId},
};
use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct Journal {
    path: PathBuf,
    id: SessionId,
    writer: File,
    seq: u64,
    failed: bool,
    offset: u64,
    checkpoints: Arc<Vec<(u64, u64)>>,
    fingerprint: blake3::Hasher,
}

impl Journal {
    pub fn create(state: &Path, id: SessionId) -> io::Result<Self> {
        validate_id(&id)?;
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
        File::open(&directory)?.sync_all()?;
        File::open(&sessions)?.sync_all()?;
        File::open(state)?.sync_all()?;
        Ok(Self {
            path,
            id,
            writer,
            seq: 0,
            failed: false,
            offset: 0,
            checkpoints: Arc::new(vec![(0, 0)]),
            fingerprint: blake3::Hasher::new(),
        })
    }

    pub fn append(&mut self, turn_id: Option<TurnId>, event: Event) -> io::Result<Record> {
        self.append_at(turn_id, event, Utc::now())
    }

    pub fn append_at(
        &mut self,
        turn_id: Option<TurnId>,
        event: Event,
        at: chrono::DateTime<Utc>,
    ) -> io::Result<Record> {
        if self.failed {
            return Err(io::Error::other("journal previously failed"));
        }
        let record = Record {
            v: 1,
            session_id: self.id.clone(),
            seq: self.seq + 1,
            at,
            turn_id,
            event,
        };
        self.write_record(&record)?;
        Ok(record)
    }

    pub fn import_record(&mut self, mut record: Record) -> io::Result<()> {
        if record.v != 1 || record.seq != self.seq + 1 {
            return Err(io::Error::other(
                "Invalid archive journal sequence or version",
            ));
        }
        record.session_id = self.id.clone();
        self.write_record_with_limit(&record, LEGACY_RECORD_BYTES)
    }

    fn write_record(&mut self, record: &Record) -> io::Result<()> {
        self.write_record_with_limit(record, MAX_RECORD_BYTES)
    }

    fn write_record_with_limit(&mut self, record: &Record, limit: usize) -> io::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        if line.len() > limit {
            return Err(io::Error::other("journal record exceeds size limit"));
        }
        if let Err(error) = self.writer.write_all(&line) {
            self.failed = true;
            return Err(error);
        }
        self.advance(&line);
        Ok(())
    }

    fn advance(&mut self, line: &[u8]) {
        self.fingerprint.update(line);
        self.offset += line.len() as u64;
        self.seq += 1;
        if self.seq.is_multiple_of(128)
            || self.offset - self.checkpoints.last().expect("initial checkpoint").1 >= 1024 * 1024
        {
            Arc::make_mut(&mut self.checkpoints).push((self.seq, self.offset));
        }
    }

    pub fn open(state: &Path, id: SessionId) -> io::Result<Self> {
        Self::open_indexed(state, id, None).map(|(journal, _)| journal)
    }

    pub fn open_indexed(
        state: &Path,
        id: SessionId,
        seed: Option<&JournalIndex>,
    ) -> io::Result<(Self, bool)> {
        validate_id(&id)?;
        let path = state.join("sessions").join(&id.0).join("events.jsonl");
        let writer = OpenOptions::new().read(true).append(true).open(&path)?;
        let mut journal = Self {
            path,
            id,
            writer,
            seq: 0,
            offset: 0,
            failed: false,
            checkpoints: Arc::new(vec![(0, 0)]),
            fingerprint: blake3::Hasher::new(),
        };
        let mut reader = BufReader::new(File::open(&journal.path)?);
        let mut reused = false;
        if let Some(seed) = seed.filter(|index| index.offset > 0 && index.seq > 0) {
            let mut fingerprint = blake3::Hasher::new();
            let read = io::copy(&mut (&mut reader).take(seed.offset), &mut fingerprint)?;
            if read == seed.offset
                && fingerprint.finalize().as_bytes() == seed.fingerprint.as_slice()
            {
                journal.seq = seed.seq;
                journal.offset = seed.offset;
                journal.fingerprint = fingerprint;
                journal.checkpoints = Arc::new(seed.checkpoints.clone());
                reused = true;
            } else {
                reader.seek(SeekFrom::Start(0))?;
            }
        }
        let mut line = Vec::new();
        loop {
            line.clear();
            let size = read_line(&mut reader, &mut line)?;
            if size == 0 {
                break;
            }
            if size > LEGACY_RECORD_BYTES {
                return Err(invalid(
                    &journal.id,
                    journal.offset,
                    "record exceeds compatibility limit",
                ));
            }
            if !line.ends_with(b"\n") {
                if size as u64 + journal.offset != reader.get_ref().metadata()?.len() {
                    return Err(invalid(
                        &journal.id,
                        journal.offset,
                        "record exceeds compatibility limit",
                    ));
                }
                let mut partial = journal.path.with_extension("partial");
                if partial.exists() {
                    partial = journal
                        .path
                        .with_extension(format!("partial.{}", SessionId::fresh().0));
                }
                atomic_write(&partial, &line)?;
                journal.writer.set_len(journal.offset)?;
                journal.sync()?;
                break;
            }
            decode(&journal.id, &line, journal.seq + 1, journal.offset)?;
            journal.advance(&line);
        }
        Ok((journal, reused))
    }

    pub fn sync(&self) -> io::Result<()> {
        self.writer.sync_data()
    }

    pub fn directory(&self) -> &Path {
        self.path.parent().expect("journal directory")
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        *self.fingerprint.finalize().as_bytes()
    }

    pub fn checkpoints(&self) -> &[(u64, u64)] {
        &self.checkpoints
    }

    pub fn page(&self, after: u64, through: u64, budget: usize) -> io::Result<Vec<Record>> {
        self.reader().page(after, through, budget)
    }

    pub fn reader(&self) -> JournalReader {
        JournalReader {
            path: self.path.clone(),
            id: self.id.clone(),
            watermark: self.seq,
            offset: self.offset,
            checkpoints: self.checkpoints.clone(),
        }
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

pub struct JournalReader {
    path: PathBuf,
    id: SessionId,
    watermark: u64,
    offset: u64,
    checkpoints: Arc<Vec<(u64, u64)>>,
}

impl JournalReader {
    pub fn watermark(&self) -> u64 {
        self.watermark
    }

    pub fn copy_prefix(
        &self,
        staging_root: &Path,
        id: SessionId,
        through: u64,
    ) -> io::Result<Journal> {
        let mut fork = Journal::create(staging_root, id.clone())?;
        let mut copied_artifacts = false;
        while fork.seq < through {
            for mut record in self.page(fork.seq, through, LEGACY_RECORD_BYTES)? {
                let artifact = artifact_path(&record);
                if let Some(path) = artifact.as_deref() {
                    let source = self.path.parent().expect("journal directory").join(path);
                    let destination = fork.directory().join(path);
                    if !copied_artifacts {
                        DirBuilder::new()
                            .mode(0o700)
                            .recursive(true)
                            .create(fork.directory().join("artifacts"))?;
                        copied_artifacts = true;
                    }
                    match std::fs::hard_link(source, destination) {
                        Ok(()) => {}
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                            ) => {}
                        Err(error) => return Err(error),
                    }
                }
                record.session_id = id.clone();
                fork.write_record_with_limit(&record, LEGACY_RECORD_BYTES)?;
            }
        }
        if copied_artifacts {
            File::open(fork.directory().join("artifacts"))?.sync_all()?;
            File::open(fork.directory())?.sync_all()?;
        }
        fork.sync()?;
        Ok(fork)
    }

    pub fn page(&self, after: u64, through: u64, budget: usize) -> io::Result<Vec<Record>> {
        if after > through || through > self.watermark {
            return Err(invalid(&self.id, self.offset, "invalid replay range"));
        }
        let mut records = Vec::new();
        if after == through {
            return Ok(records);
        }
        let index = self.checkpoints.partition_point(|(seq, _)| *seq <= after);
        let (mut seq, mut offset) = self.checkpoints[index - 1];
        let mut reader = BufReader::new(File::open(&self.path)?);
        reader.seek(SeekFrom::Start(offset))?;
        let mut line = Vec::new();
        let mut bytes = 0;
        while seq < through {
            line.clear();
            let size = read_line(&mut reader, &mut line)?;
            if !line.ends_with(b"\n") {
                return Err(invalid(&self.id, offset, "incomplete or oversized record"));
            }
            seq += 1;
            if seq > after {
                if size > budget && records.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        invalid(&self.id, offset, "record exceeds replay page limit"),
                    ));
                }
                if bytes + size > budget {
                    break;
                }
                records.push(decode(&self.id, &line, seq, offset)?);
                bytes += size;
                if bytes == budget {
                    break;
                }
            }
            offset += size as u64;
        }
        Ok(records)
    }
}

/// Files referenced by journal events, shared by forks and portable snapshots.
pub fn artifact_path(record: &Record) -> Option<String> {
    match &record.event {
        Event::ImageArtifact { path, .. } => {
            paper_core::artifact::relative_path(path).map(str::to_owned)
        }
        Event::ToolCompleted { name, result, .. } if name == "vplot" && result.ok => result
            .data
            .as_ref()
            .and_then(|d| d["id"].as_str())
            .and_then(paper_core::artifact::plot_path),
        _ => None,
    }
}

fn decode(id: &SessionId, line: &[u8], seq: u64, offset: u64) -> io::Result<Record> {
    let record: Record =
        serde_json::from_slice(line).map_err(|error| invalid(id, offset, error))?;
    if record.v != 1 || record.session_id != *id || record.seq != seq {
        return Err(invalid(
            id,
            offset,
            format!("expected v1 record at sequence {seq} for {}", id.0),
        ));
    }
    Ok(record)
}

fn invalid(id: &SessionId, offset: u64, error: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("session {} at byte {offset}: {error}", id.0),
    )
}

pub struct JournalIndex {
    pub seq: u64,
    pub offset: u64,
    pub fingerprint: Vec<u8>,
    pub checkpoints: Vec<(u64, u64)>,
}

pub const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;
pub const LEGACY_RECORD_BYTES: usize = 30 * 1024 * 1024;

fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<usize> {
    reader
        .take((LEGACY_RECORD_BYTES + 1) as u64)
        .read_until(b'\n', line)
}

fn validate_id(id: &SessionId) -> io::Result<()> {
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
    Ok(())
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)?;
    File::open(path.parent().expect("file directory"))?.sync_all()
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
