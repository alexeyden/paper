use crate::{atomic_write, Journal, JournalIndex};
use paper_core::{ids::SessionId, session::SessionMeta};
use rusqlite::{params, Connection, OptionalExtension};
use std::{collections::HashMap, fs::OpenOptions, io, os::unix::fs::OpenOptionsExt, path::Path};

pub struct Catalog(pub(crate) Connection);

pub struct IndexedSession {
    pub meta: SessionMeta,
    pub journal: JournalIndex,
    pub recovery: serde_json::Value,
}

impl Catalog {
    pub fn open(state: &Path) -> rusqlite::Result<Self> {
        let path = state.join("paper.db");
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|_| rusqlite::Error::InvalidPath(path.clone()))?;
        let mut db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(2))?;
        let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > 7 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let tx = db.transaction()?;
        if version < 1 {
            tx.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, name TEXT NOT NULL, cwd TEXT NOT NULL,
                    model TEXT NOT NULL, provider TEXT NOT NULL, status TEXT NOT NULL,
                    archived INTEGER NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                    indexed_seq INTEGER NOT NULL, indexed_offset INTEGER NOT NULL,
                    metadata TEXT NOT NULL
                );
                CREATE INDEX sessions_name ON sessions(name);
                CREATE INDEX sessions_activity ON sessions(archived, updated_at DESC);
                CREATE TABLE checkpoints (
                    session_id TEXT NOT NULL, seq INTEGER NOT NULL, offset INTEGER NOT NULL,
                    PRIMARY KEY(session_id, seq)
                );",
            )?;
        }
        if version < 2 {
            tx.execute_batch(
                "CREATE TABLE view_preferences (
                    session_id TEXT NOT NULL, block_id TEXT NOT NULL, collapsed INTEGER NOT NULL,
                    PRIMARY KEY(session_id, block_id)
                );
                PRAGMA user_version = 2;",
            )?;
        }
        if version < 3 {
            tx.execute_batch(
                "ALTER TABLE sessions ADD COLUMN fingerprint BLOB;
                 ALTER TABLE sessions ADD COLUMN recovery TEXT;
                 PRAGMA user_version = 3;",
            )?;
        }
        if version < 4 {
            tx.execute_batch(include_str!("schedule.sql"))?;
        }
        if version < 5 {
            tx.execute_batch(
                "ALTER TABLE schedules ADD COLUMN failure TEXT;
                 ALTER TABLE schedules ADD COLUMN missed_at_startup INTEGER NOT NULL DEFAULT 0;
                 PRAGMA user_version = 5;",
            )?;
        }
        if version < 6 {
            tx.execute_batch(include_str!("peer.sql"))?;
        }
        if version < 7 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS project_memory (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    repo BLOB NOT NULL,
                    text TEXT NOT NULL,
                    UNIQUE(repo, text)
                );
                CREATE INDEX IF NOT EXISTS project_memory_repo ON project_memory(repo, id);
                PRAGMA user_version = 7;",
            )?;
        }
        tx.commit()?;
        Ok(Self(db))
    }

    pub fn project_memory(&self, repo: &Path) -> rusqlite::Result<Vec<(i64, String)>> {
        let mut query = self
            .0
            .prepare("SELECT id, text FROM project_memory WHERE repo=?1 ORDER BY id")?;
        let entries = query.query_map([repo.as_os_str().as_encoded_bytes()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        entries.collect()
    }

    pub fn remember_project(&self, repo: &Path, text: &str) -> rusqlite::Result<Option<i64>> {
        let repo = repo.as_os_str().as_encoded_bytes();
        self.0.execute(
            "INSERT INTO project_memory(repo, text)
             SELECT ?1, ?2 WHERE (SELECT COUNT(*) FROM project_memory WHERE repo=?1) < 32
             ON CONFLICT(repo, text) DO NOTHING",
            params![repo, text],
        )?;
        self.0
            .query_row(
                "SELECT id FROM project_memory WHERE repo=?1 AND text=?2",
                params![repo, text],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn project_note(&self, repo: &Path, id: i64) -> rusqlite::Result<Option<String>> {
        self.0
            .query_row(
                "SELECT text FROM project_memory WHERE repo=?1 AND id=?2",
                params![repo.as_os_str().as_encoded_bytes(), id],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn forget_project_memory(&self, repo: &Path, id: i64) -> rusqlite::Result<bool> {
        Ok(self.0.execute(
            "DELETE FROM project_memory WHERE repo=?1 AND id=?2",
            params![repo.as_os_str().as_encoded_bytes(), id],
        )? != 0)
    }

    pub fn remove_projection(&mut self, id: &SessionId) -> rusqlite::Result<()> {
        let tx = self.0.transaction()?;
        tx.execute("DELETE FROM checkpoints WHERE session_id=?1", [&id.0])?;
        tx.execute("DELETE FROM peer_projection WHERE session=?1", [&id.0])?;
        tx.execute("DELETE FROM sessions WHERE id=?1", [&id.0])?;
        tx.commit()
    }

    pub fn delete_session(&mut self, id: &SessionId) -> rusqlite::Result<()> {
        let tx = self.0.transaction()?;
        for sql in [
            "DELETE FROM checkpoints WHERE session_id=?1",
            "DELETE FROM view_preferences WHERE session_id=?1",
            "DELETE FROM schedules WHERE session_id=?1",
            "DELETE FROM pending_inputs WHERE session_id=?1",
            "DELETE FROM schedule_operations WHERE session_id=?1",
            "DELETE FROM peer_projection WHERE session=?1",
            "DELETE FROM claims WHERE owner=?1",
            "DELETE FROM waits WHERE caller=?1 OR target=?1",
            "DELETE FROM notices WHERE recipient=?1",
            "DELETE FROM peer_receipts WHERE caller=?1",
            "DELETE FROM spawns WHERE child=?1 OR parent=?1",
            "DELETE FROM sessions WHERE id=?1",
        ] {
            tx.execute(sql, [&id.0])?;
        }
        tx.commit()
    }

    pub fn indexed(&self, id: &SessionId) -> io::Result<Option<IndexedSession>> {
        let row = self
            .0
            .query_row(
                "SELECT metadata, indexed_seq, indexed_offset, fingerprint, recovery FROM sessions
             WHERE id=?1 AND fingerprint IS NOT NULL AND recovery IS NOT NULL",
                [&id.0],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(io::Error::other)?;
        let Some((metadata, seq, offset, fingerprint, recovery)) = row else {
            return Ok(None);
        };
        let mut stmt = self
            .0
            .prepare("SELECT seq, offset FROM checkpoints WHERE session_id=?1 ORDER BY seq")
            .map_err(io::Error::other)?;
        let checkpoints = stmt
            .query_map([&id.0], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(io::Error::other)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(io::Error::other)?;
        if checkpoints.first() != Some(&(0, 0))
            || checkpoints
                .last()
                .is_some_and(|&(last_seq, last_offset)| last_seq > seq || last_offset > offset)
            || !checkpoints
                .windows(2)
                .all(|pair| pair[1].0 > pair[0].0 && pair[1].1 > pair[0].1)
        {
            return Ok(None);
        }
        Ok(Some(IndexedSession {
            meta: serde_json::from_str(&metadata)?,
            journal: JournalIndex {
                seq,
                offset,
                fingerprint,
                checkpoints,
            },
            recovery: serde_json::from_str(&recovery)?,
        }))
    }

    pub fn index(
        &mut self,
        journal: &Journal,
        meta: &SessionMeta,
        recovery: &serde_json::Value,
        rebuild: bool,
        waiting_ready_at: Option<i64>,
        inputs: &[paper_core::schedule::PendingInput],
    ) -> io::Result<()> {
        let encoded = serde_json::to_string(meta)?;
        atomic_write(&journal.directory().join("meta.json"), encoded.as_bytes())?;
        self.index_transaction(
            journal,
            meta,
            &encoded,
            &recovery.to_string(),
            rebuild,
            waiting_ready_at,
            inputs,
        )
        .map_err(io::Error::other)
    }

    fn index_transaction(
        &mut self,
        journal: &Journal,
        meta: &SessionMeta,
        encoded: &str,
        recovery: &str,
        rebuild: bool,
        waiting_ready_at: Option<i64>,
        inputs: &[paper_core::schedule::PendingInput],
    ) -> anyhow::Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO sessions (id,name,cwd,model,provider,status,archived,created_at,updated_at,
             indexed_seq,indexed_offset,metadata,fingerprint,recovery,waiting_ready_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, cwd=excluded.cwd, model=excluded.model,
             provider=excluded.provider, status=excluded.status, archived=excluded.archived,
             created_at=excluded.created_at, updated_at=excluded.updated_at, indexed_seq=excluded.indexed_seq,
             indexed_offset=excluded.indexed_offset, metadata=excluded.metadata, fingerprint=excluded.fingerprint,
             recovery=excluded.recovery, waiting_ready_at=excluded.waiting_ready_at",
            params![meta.id.0, meta.name, meta.cwd, meta.model, meta.provider,
                format!("{:?}", meta.status).to_lowercase(), meta.archived,
                meta.created_at.to_rfc3339(), meta.updated_at.to_rfc3339(),
                journal.watermark(), journal.offset(), encoded, journal.fingerprint().as_slice(), recovery, waiting_ready_at],
        )?;
        let repo = Path::new(&meta.cwd)
            .ancestors()
            .find(|p| p.join(".git").exists())
            .and_then(Path::to_str);
        tx.execute(
            "INSERT INTO peer_projection(session,repo,current_tool,parent) VALUES(?,?,?,?)
             ON CONFLICT(session) DO UPDATE SET repo=excluded.repo,current_tool=excluded.current_tool,parent=excluded.parent",
            params![meta.id.0, repo, meta.current_tool, meta.policy.as_ref().and_then(|policy|policy.parent.as_ref()).map(|id|&id.0)],
        )?;
        if meta.archived {
            tx.execute(
                "UPDATE waits SET state='settled' WHERE caller=? AND state='pending'",
                [&meta.id.0],
            )?;
            tx.execute("UPDATE notices SET state='settled',envelope='{}' WHERE recipient=? AND state='pending'",[&meta.id.0])?;
            tx.execute("DELETE FROM claims WHERE owner=?1", [&meta.id.0])?;
            tx.execute("DELETE FROM schedules WHERE session_id=?1", [&meta.id.0])?;
            tx.execute(
                "UPDATE pending_inputs SET state='settled' WHERE session_id=?1 AND state='queued'",
                [&meta.id.0],
            )?;
        }
        if rebuild {
            tx.execute("DELETE FROM checkpoints WHERE session_id=?1", [&meta.id.0])?;
        }
        let last: Option<u64> = tx.query_row(
            "SELECT MAX(seq) FROM checkpoints WHERE session_id=?1",
            [&meta.id.0],
            |row| row.get(0),
        )?;
        let checkpoints = journal.checkpoints();
        let first = last.map_or(0, |last| {
            checkpoints.partition_point(|(seq, _)| *seq <= last)
        });
        let mut insert = tx.prepare("INSERT INTO checkpoints VALUES (?1, ?2, ?3)")?;
        for (sequence, offset) in &checkpoints[first..] {
            insert.execute(params![meta.id.0, sequence, offset])?;
        }
        drop(insert);
        for input in inputs {
            crate::schedule::insert_input(&tx, input)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn session_ids(&self) -> rusqlite::Result<Vec<SessionId>> {
        let mut query = self.0.prepare("SELECT id FROM sessions")?;
        let rows = query.query_map([], |row| row.get(0).map(SessionId))?;
        rows.collect()
    }

    pub fn list(&self) -> io::Result<Vec<SessionMeta>> {
        let rows = (|| {
            let mut stmt = self
                .0
                .prepare("SELECT metadata FROM sessions ORDER BY archived, updated_at DESC, id")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })()
        .map_err(io::Error::other)?;
        rows.iter()
            .map(|row| serde_json::from_str(row).map_err(Into::into))
            .collect()
    }

    pub fn lookup(&self, query: &str) -> io::Result<Vec<SessionMeta>> {
        let rows = (|| {
            if let Some(exact) = self
                .0
                .query_row(
                    "SELECT metadata FROM sessions WHERE id=?1",
                    [query],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                return Ok(vec![exact]);
            }
            let mut stmt = self
                .0
                .prepare("SELECT metadata FROM sessions WHERE name=?1 ORDER BY id")?;
            let rows = stmt.query_map([query], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })()
        .map_err(io::Error::other)?;
        rows.iter()
            .map(|row| serde_json::from_str(row).map_err(Into::into))
            .collect()
    }

    pub fn preferences_between(
        &self,
        id: &SessionId,
        after: u64,
        through: u64,
    ) -> rusqlite::Result<HashMap<String, bool>> {
        let mut query = self.0.prepare(
            "SELECT block_id, collapsed FROM view_preferences
             WHERE session_id=?1 AND CAST(block_id AS INTEGER)>?2 AND CAST(block_id AS INTEGER)<=?3",
        )?;
        let rows = query.query_map(params![id.0, after, through], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        rows.collect()
    }

    pub fn preferences(&self, id: &SessionId) -> rusqlite::Result<HashMap<String, bool>> {
        let mut stmt = self
            .0
            .prepare("SELECT block_id, collapsed FROM view_preferences WHERE session_id=?1")?;
        let rows = stmt.query_map([&id.0], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    pub fn preference(&self, id: &SessionId, block: &str, collapsed: bool) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT INTO view_preferences VALUES (?1, ?2, ?3)
             ON CONFLICT(session_id, block_id) DO UPDATE SET collapsed=excluded.collapsed",
            params![id.0, block, collapsed],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_four_upgrade_preserves_active_schedules() {
        let root = tempfile::tempdir().unwrap();
        let mut catalog = Catalog::open(root.path()).unwrap();
        let session = SessionId("fixture".into());
        let mut journal = Journal::create(root.path(), session.clone()).unwrap();
        journal
            .append(
                None,
                paper_core::event::Event::SessionCreated {
                    cwd: "/tmp".into(),
                    model: "fixture".into(),
                    route: None,
                },
            )
            .unwrap();
        let now = chrono::Utc::now();
        let meta = SessionMeta {
            id: session.clone(),
            name: "existing".into(),
            cwd: "/tmp".into(),
            model: "fixture".into(),
            provider: "deepseek".into(),
            route: Default::default(),
            status: paper_core::event::Status::Idle,
            archived: false,
            created_at: now,
            updated_at: now,
            policy: None,
            current_tool: None,
            provenance: None,
        };
        catalog
            .index(&journal, &meta, &serde_json::json!({}), true, None, &[])
            .unwrap();
        let schedule = paper_core::schedule::ScheduleRequest {
            kind: paper_core::schedule::TriggerKind::Once,
            cron: None,
            at: Some(now + chrono::Duration::hours(1)),
            timezone: Some("UTC".into()),
            catch_up: false,
            prompt: "Existing reminder".into(),
        }
        .prepare(session.clone(), now)
        .unwrap();
        catalog.create_schedule(schedule.clone(), None).unwrap();
        catalog
            .0
            .execute_batch(
                "ALTER TABLE schedules DROP COLUMN failure;
             ALTER TABLE schedules DROP COLUMN missed_at_startup;
             PRAGMA user_version = 4;",
            )
            .unwrap();
        drop(catalog);

        let catalog = Catalog::open(root.path()).unwrap();
        let listing = catalog.schedule_listing(&session).unwrap();
        assert_eq!(listing.schedules[0].id, schedule.id);
        assert!(listing.failed_schedules.is_empty());
    }

    #[test]
    fn versions_one_through_three_upgrade_and_preserve_preferences() {
        for version in [1, 2, 3] {
            let root = tempfile::tempdir().unwrap();
            let session = SessionId("fixture".into());
            let catalog = Catalog::open(root.path()).unwrap();
            catalog.0.execute_batch("DROP TABLE schedules; DROP TABLE pending_inputs; DROP TABLE schedule_operations; DROP INDEX sessions_ready_wait; ALTER TABLE sessions DROP COLUMN waiting_ready_at;").unwrap();
            if version < 3 {
                catalog
                    .0
                    .execute_batch(
                        "ALTER TABLE sessions DROP COLUMN fingerprint;
                    ALTER TABLE sessions DROP COLUMN recovery;",
                    )
                    .unwrap();
            }
            if version == 3 {
                let mut journal = Journal::create(root.path(), session.clone()).unwrap();
                journal
                    .append(
                        None,
                        paper_core::event::Event::SessionCreated {
                            cwd: "/tmp".into(),
                            model: "fixture".into(),
                            route: None,
                        },
                    )
                    .unwrap();
                let meta = SessionMeta {
                    id: session.clone(),
                    name: "existing".into(),
                    cwd: "/tmp".into(),
                    model: "fixture".into(),
                    provider: "deepseek".into(),
                    route: Default::default(),
                    status: paper_core::event::Status::Idle,
                    archived: false,
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                    policy: None,
                    current_tool: None,
                    provenance: None,
                };
                // Add the fixture before the migration so it exercises the pre-M3 projection layout.
                catalog.0.execute(
                    "INSERT INTO sessions (id,name,cwd,model,provider,status,archived,created_at,updated_at,indexed_seq,indexed_offset,metadata)
                    VALUES (?1,?2,?3,?4,?5,'idle',0,?6,?6,1,?7,?8)",
                    params![meta.id.0,meta.name,meta.cwd,meta.model,meta.provider,meta.created_at.to_rfc3339(),journal.offset(),serde_json::to_string(&meta).unwrap()],
                ).unwrap();
                catalog.preference(&session, "4", true).unwrap();
                catalog
                    .0
                    .pragma_update(None, "user_version", version)
                    .unwrap();
                drop(catalog);
                let migrated = Catalog::open(root.path()).unwrap();
                assert_eq!(migrated.list().unwrap()[0].id, meta.id);
                assert!(migrated.preferences(&session).unwrap()["4"]);
                assert!(migrated.schedules(&session).unwrap().is_empty());
                continue;
            }
            if version == 1 {
                catalog
                    .0
                    .execute_batch("DROP TABLE view_preferences")
                    .unwrap();
            } else {
                catalog.preference(&session, "4", true).unwrap();
            }
            catalog
                .0
                .pragma_update(None, "user_version", version)
                .unwrap();
            drop(catalog);
            let catalog = Catalog::open(root.path()).unwrap();
            let schema: u32 = catalog
                .0
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(schema, 7);
            assert_eq!(
                catalog.preferences(&session).unwrap().get("4").copied(),
                (version >= 2).then_some(true)
            );
            assert!(catalog.indexed(&session).unwrap().is_none());
        }
    }
}
