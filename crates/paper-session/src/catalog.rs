use crate::{atomic_write, Journal, JournalIndex};
use paper_core::{
    ids::{SessionId, TurnId},
    session::SessionMeta,
};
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
        if version > 9 {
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
        if version < 8 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS quota_usage (
                    account TEXT NOT NULL,
                    auth TEXT NOT NULL,
                    model TEXT NOT NULL,
                    day TEXT NOT NULL,
                    fresh_input INTEGER NOT NULL DEFAULT 0,
                    cached_input INTEGER NOT NULL DEFAULT 0,
                    output INTEGER NOT NULL DEFAULT 0,
                    turns INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (account, auth, model, day)
                );
                CREATE TABLE IF NOT EXISTS quota_state (
                    account TEXT PRIMARY KEY,
                    used_percent REAL,
                    window_minutes INTEGER,
                    resets_at INTEGER,
                    observed_at INTEGER,
                    exhausted_until INTEGER
                );
                PRAGMA user_version = 8;",
            )?;
        }
        if version < 9 {
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS quota_short_window (
                    account TEXT PRIMARY KEY,
                    used_percent REAL NOT NULL,
                    resets_at INTEGER
                );
                PRAGMA user_version = 9;",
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

    pub fn record_usage(
        &self,
        account: &str,
        auth: &str,
        model: &str,
        at: chrono::DateTime<chrono::Utc>,
        usage: &paper_core::event::Usage,
    ) -> rusqlite::Result<()> {
        let cached = usage.cached_input_tokens.unwrap_or(0);
        let fresh = usage.prompt_tokens.saturating_sub(cached);
        let output = usage.completion_tokens;
        let day = at.format("%Y-%m-%d").to_string();
        self.0.execute(
            "INSERT INTO quota_usage(account,auth,model,day,fresh_input,cached_input,output,turns)
             VALUES (?1,?2,?3,?4,?5,?6,?7,1)
             ON CONFLICT(account,auth,model,day) DO UPDATE SET
               fresh_input=fresh_input+excluded.fresh_input,
               cached_input=cached_input+excluded.cached_input,
               output=output+excluded.output,
               turns=turns+1",
            params![account, auth, model, day, fresh, cached, output],
        )?;
        Ok(())
    }

    /// Store a provider rate-limit snapshot. Returns whether it differed
    /// materially from the previous one, so callers can avoid journal spam.
    pub fn record_rate_limit(
        &self,
        account: &str,
        snapshot: &paper_core::event::RateLimitSnapshot,
        now: i64,
    ) -> rusqlite::Result<bool> {
        let tx = self.0.unchecked_transaction()?;
        let current: Option<(Option<f64>, Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT used_percent, window_minutes, resets_at FROM quota_state WHERE account=?1",
                [account],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let changed = match current {
            Some((used, window, resets)) => {
                // Reset times derived from a relative header drift by the
                // length of each turn; only a materially different horizon
                // means the window moved.
                let reset_changed = match (resets, snapshot.resets_at) {
                    (Some(old), Some(new)) => (old - new).abs() >= 120,
                    (None, None) => false,
                    _ => true,
                };
                used.is_none_or(|used| (used - snapshot.used_percent).abs() >= 0.5)
                    || window != Some(snapshot.window_minutes as i64)
                    || reset_changed
            }
            None => true,
        };
        tx.execute(
            "INSERT INTO quota_state(account,used_percent,window_minutes,resets_at,observed_at)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(account) DO UPDATE SET
               used_percent=excluded.used_percent,
               window_minutes=excluded.window_minutes,
               resets_at=excluded.resets_at,
               observed_at=excluded.observed_at",
            params![
                account,
                snapshot.used_percent,
                snapshot.window_minutes as i64,
                snapshot.resets_at,
                now
            ],
        )?;
        if let Some(window) = &snapshot.short_window {
            tx.execute(
                "INSERT INTO quota_short_window(account,used_percent,resets_at)
                 VALUES (?1,?2,?3)
                 ON CONFLICT(account) DO UPDATE SET
                   used_percent=excluded.used_percent, resets_at=excluded.resets_at",
                params![account, window.used_percent, window.resets_at],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn quota_short_window(
        &self,
        account: &str,
    ) -> rusqlite::Result<Option<paper_core::event::QuotaWindow>> {
        self.0
            .query_row(
                "SELECT used_percent,resets_at FROM quota_short_window WHERE account=?1",
                [account],
                |row| {
                    Ok(paper_core::event::QuotaWindow {
                        label: "5h".into(),
                        used_percent: row.get(0)?,
                        resets_at: row.get(1)?,
                    })
                },
            )
            .optional()
    }

    pub fn quota_state(&self, account: &str) -> rusqlite::Result<Option<QuotaState>> {
        self.0
            .query_row(
                "SELECT used_percent, window_minutes, resets_at, observed_at, exhausted_until
                 FROM quota_state WHERE account=?1",
                [account],
                |row| {
                    Ok(QuotaState {
                        used_percent: row.get(0)?,
                        window_minutes: row.get(1)?,
                        resets_at: row.get(2)?,
                        observed_at: row.get(3)?,
                        exhausted_until: row.get(4)?,
                    })
                },
            )
            .optional()
    }

    pub fn set_exhausted_until(&self, account: &str, until: i64) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT INTO quota_state(account,exhausted_until) VALUES (?1,?2)
             ON CONFLICT(account) DO UPDATE SET exhausted_until=excluded.exhausted_until",
            params![account, until],
        )?;
        Ok(())
    }

    pub fn fresh_tokens_since(&self, account: &str, day: &str) -> rusqlite::Result<u64> {
        let total: i64 = self.0.query_row(
            "SELECT COALESCE(SUM(fresh_input + output),0) FROM quota_usage
             WHERE account=?1 AND day>=?2",
            params![account, day],
            |row| row.get(0),
        )?;
        Ok(total.max(0) as u64)
    }

    pub fn quota_report(&self, since: &str) -> rusqlite::Result<Vec<QuotaUsageRow>> {
        let mut stmt = self.0.prepare(
            "SELECT account, auth, model, day, fresh_input, cached_input, output, turns
             FROM quota_usage WHERE day>=?1 ORDER BY account, day, model",
        )?;
        let rows = stmt.query_map([since], |row| {
            Ok(QuotaUsageRow {
                account: row.get(0)?,
                auth: row.get(1)?,
                model: row.get(2)?,
                day: row.get(3)?,
                fresh_input: row.get(4)?,
                cached_input: row.get(5)?,
                output: row.get(6)?,
                turns: row.get(7)?,
            })
        })?;
        rows.collect()
    }

    /// Lifetime child count for display, and currently occupied slots.
    pub fn spawn_counts(&self, parent: &SessionId) -> rusqlite::Result<(usize, usize)> {
        let total = self.0.query_row(
            "SELECT COUNT(*) FROM spawns WHERE parent=?1 AND failure IS NULL",
            [&parent.0],
            |row| row.get(0),
        )?;
        Ok((total, self.active_children(parent)?))
    }

    // A task can be queued before the dispatcher marks its session busy.
    // Share the predicate between admission and the status panel.
    const ACTIVE_CHILDREN: &'static str = "FROM spawns s LEFT JOIN sessions c ON c.id=s.child
             WHERE s.parent=?1 AND s.failure IS NULL AND (c.status='busy' OR EXISTS (
                 SELECT 1 FROM pending_inputs WHERE id='input_task_'||s.child AND state='queued'
             ))";

    fn active_children(&self, parent: &SessionId) -> rusqlite::Result<usize> {
        self.0.query_row(
            &format!("SELECT COUNT(*) {}", Self::ACTIVE_CHILDREN),
            [&parent.0],
            |row| row.get(0),
        )
    }

    pub fn active_agent_labels(&self, parent: &SessionId) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.0.prepare_cached(&format!(
            "SELECT CASE WHEN c.name != s.child THEN c.name
             ELSE substr(trim(json_extract(s.payload, '$.prompt')),1,120) END
             {} ORDER BY s.rowid",
            Self::ACTIVE_CHILDREN
        ))?;
        let rows = stmt.query_map([&parent.0], |row| row.get(0))?;
        rows.collect()
    }

    /// Returns a rejection message when a spawn would exceed the configured
    /// child, concurrency or depth limits.
    pub fn spawn_admission(
        &self,
        parent: &SessionId,
        turn: Option<&TurnId>,
        max_children_per_turn: usize,
        max_concurrent: usize,
        max_depth: usize,
    ) -> rusqlite::Result<Option<String>> {
        let mut depth = 0usize;
        let mut current = parent.0.clone();
        for _ in 0..64 {
            let up: Option<String> = self
                .0
                .query_row(
                    "SELECT parent FROM spawns WHERE child=?1",
                    [&current],
                    |row| row.get(0),
                )
                .optional()?;
            match up {
                Some(up) => {
                    depth += 1;
                    current = up;
                }
                None => break,
            }
        }
        if depth >= max_depth {
            return Ok(Some(format!(
                "Spawn depth limit of {max_depth} reached; this session cannot spawn children"
            )));
        }
        // The reservation survives waits and restarts. Completed children still
        // count in their originating turn, never against a later prompt.
        if let Some(turn) = turn {
            let count: usize = self.0.query_row(
                "SELECT COUNT(*) FROM spawns WHERE parent=?1 AND failure IS NULL
                 AND json_extract(payload,'$.parent_turn')=?2",
                params![parent.0, turn.0],
                |row| row.get(0),
            )?;
            if count >= max_children_per_turn {
                return Ok(Some(format!(
                    "Spawn limit of {max_children_per_turn} children reached for this turn"
                )));
            }
        }
        if self.active_children(parent)? >= max_concurrent {
            return Ok(Some(format!(
                "Concurrent child limit of {max_concurrent} reached for this session"
            )));
        }
        Ok(None)
    }
}

#[derive(Debug, Clone, Default)]
pub struct QuotaState {
    pub used_percent: Option<f64>,
    pub window_minutes: Option<i64>,
    pub resets_at: Option<i64>,
    pub observed_at: Option<i64>,
    pub exhausted_until: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct QuotaUsageRow {
    pub account: String,
    pub auth: String,
    pub model: String,
    pub day: String,
    pub fresh_input: i64,
    pub cached_input: i64,
    pub output: i64,
    pub turns: i64,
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
            effort: Default::default(),
            preset: None,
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
                    effort: Default::default(),
                    preset: None,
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
            assert_eq!(schema, 9);
            assert_eq!(
                catalog.preferences(&session).unwrap().get("4").copied(),
                (version >= 2).then_some(true)
            );
            assert!(catalog.indexed(&session).unwrap().is_none());
        }
    }

    #[test]
    fn quota_ledger_and_spawn_admission_follow_the_configured_limits() {
        let root = tempfile::tempdir().unwrap();
        let catalog = Catalog::open(root.path()).unwrap();
        let at = chrono::Utc::now();
        let first = paper_core::event::Usage {
            prompt_tokens: 1_000,
            completion_tokens: 50,
            total_tokens: 1_050,
            cached_input_tokens: Some(400),
            ..Default::default()
        };
        let second = paper_core::event::Usage {
            prompt_tokens: 200,
            completion_tokens: 10,
            total_tokens: 210,
            cached_input_tokens: Some(0),
            ..Default::default()
        };
        catalog
            .record_usage("acct", "chatgpt_plan", "openai/gpt-fixture", at, &first)
            .unwrap();
        catalog
            .record_usage("acct", "chatgpt_plan", "openai/gpt-fixture", at, &second)
            .unwrap();
        let day = at.format("%Y-%m-%d").to_string();
        assert_eq!(catalog.fresh_tokens_since("acct", &day).unwrap(), 860);

        let snapshot = paper_core::event::RateLimitSnapshot {
            used_percent: 40.0,
            window_minutes: 10_080,
            short_window: Some(paper_core::event::QuotaWindow {
                label: "5h".into(),
                used_percent: 12.0,
                resets_at: Some(1_799_999_000),
            }),
            resets_at: Some(1_800_000_000),
        };
        assert!(catalog.record_rate_limit("acct", &snapshot, 100).unwrap());
        assert!(!catalog.record_rate_limit("acct", &snapshot, 200).unwrap());
        let changed = paper_core::event::RateLimitSnapshot {
            used_percent: 41.0,
            ..snapshot
        };
        assert!(catalog.record_rate_limit("acct", &changed, 300).unwrap());
        catalog.set_exhausted_until("acct", 9_999).unwrap();
        let state = catalog.quota_state("acct").unwrap().unwrap();
        assert_eq!(state.used_percent, Some(41.0));
        assert_eq!(
            catalog.quota_short_window("acct").unwrap(),
            changed.short_window
        );
        assert_eq!(state.window_minutes, Some(10_080));
        assert_eq!(state.exhausted_until, Some(9_999));

        let root = SessionId("root".into());
        let child = SessionId("child".into());
        catalog
            .0
            .execute(
                "INSERT INTO spawns(child,parent,operation,payload) VALUES(?1,?2,'op','{\"parent_turn\":\"first\"}')",
                params![child.0, root.0],
            )
            .unwrap();
        assert!(catalog
            .spawn_admission(&root, Some(&TurnId("first".into())), 1, 4, 1)
            .unwrap()
            .unwrap()
            .contains("Spawn limit"));
        assert!(catalog
            .spawn_admission(&root, Some(&TurnId("second".into())), 1, 4, 1)
            .unwrap()
            .is_none());
        assert!(catalog
            .spawn_admission(&child, None, 8, 4, 1)
            .unwrap()
            .unwrap()
            .contains("depth"));
        assert!(catalog
            .spawn_admission(&root, None, 1, 4, 2)
            .unwrap()
            .is_none());
        assert_eq!(catalog.spawn_counts(&root).unwrap(), (1, 0));
        catalog
            .0
            .execute(
                "INSERT INTO pending_inputs(id,session_id,intended_at,payload)
             VALUES('input_task_child','child',0,'{}')",
                [],
            )
            .unwrap();
        assert!(catalog
            .spawn_admission(&root, Some(&TurnId("second".into())), 1, 1, 1)
            .unwrap()
            .unwrap()
            .contains("Concurrent child limit"));
        catalog
            .0
            .execute(
                "UPDATE pending_inputs SET state='settled' WHERE id='input_task_child'",
                [],
            )
            .unwrap();
        assert!(catalog
            .spawn_admission(&root, Some(&TurnId("second".into())), 1, 1, 1)
            .unwrap()
            .is_none());
    }
}
