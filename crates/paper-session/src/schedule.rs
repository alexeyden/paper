use crate::Catalog;
use anyhow::{ensure, Context};
use chrono::{DateTime, Utc};
use paper_core::{
    ids::{GoalId, InputId, ScheduleId, SessionId, TurnId},
    schedule::{InputDelivery, InputSource, PendingInput, Schedule, TriggerKind},
};
use rusqlite::{params, OptionalExtension, Row, Transaction};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct ScheduleFailure {
    pub id: ScheduleId,
    pub session_id: SessionId,
    pub error: String,
}

#[derive(Default, Serialize)]
pub struct ScheduleListing {
    pub schedules: Vec<Schedule>,
    pub failed_schedules: Vec<ScheduleFailure>,
}

pub struct FiringBatch {
    pub scanned: usize,
    pub failures: Vec<ScheduleFailure>,
    pub count_changed_sessions: std::collections::HashSet<SessionId>,
}

struct ScheduleRow {
    id: ScheduleId,
    session_id: SessionId,
    due: i64,
    goal_id: Option<GoalId>,
    payload: rusqlite::Result<String>,
    failure: Option<String>,
    missed_at_startup: bool,
}

impl ScheduleRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: ScheduleId(row.get(0)?),
            session_id: SessionId(row.get(1)?),
            due: row.get(2)?,
            goal_id: row.get::<_, Option<String>>(3)?.map(GoalId),
            payload: row.get(4),
            failure: row.get(5)?,
            missed_at_startup: row.get(6)?,
        })
    }

    fn decode(&self) -> anyhow::Result<Schedule> {
        let payload = self
            .payload
            .as_ref()
            .ok()
            .context("Schedule payload is not readable text")?;
        let schedule: Schedule =
            serde_json::from_str(payload).context("Invalid schedule payload")?;
        ensure!(
            schedule.version == 1,
            "Unsupported schedule version {}",
            schedule.version
        );
        ensure!(
            schedule.id == self.id
                && schedule.session_id == self.session_id
                && schedule.next_due.timestamp_micros() == self.due
                && schedule.goal_id == self.goal_id,
            "Schedule payload disagrees with its indexed fields"
        );
        ensure!(
            matches!(
                (&schedule.kind, &schedule.cron),
                (TriggerKind::Cron, Some(_)) | (TriggerKind::Once, None)
            ),
            "Schedule payload has an invalid trigger"
        );
        Ok(schedule)
    }

    fn failure(&self, error: String) -> ScheduleFailure {
        ScheduleFailure {
            id: self.id.clone(),
            session_id: self.session_id.clone(),
            error,
        }
    }
}

impl Catalog {
    pub fn waiting_due(&self, now: DateTime<Utc>, after: &str) -> rusqlite::Result<Vec<SessionId>> {
        let mut stmt = self.0.prepare(
            "SELECT id FROM sessions WHERE archived=0 AND waiting_ready_at<=?1 AND id>?2
             ORDER BY id LIMIT 32",
        )?;
        let rows = stmt.query_map(params![now.timestamp_micros(), after], |row| {
            row.get(0).map(SessionId)
        })?;
        rows.collect()
    }

    pub fn schedule_operation(
        &self,
        session: &SessionId,
        seq: u64,
    ) -> anyhow::Result<Option<Schedule>> {
        let row: Option<String> = self
            .0
            .query_row(
                "SELECT payload FROM schedule_operations WHERE session_id=?1 AND start_seq=?2",
                params![session.0, seq],
                |row| row.get(0),
            )
            .optional()?;
        row.map(|row| Ok(serde_json::from_str(&row)?)).transpose()
    }

    pub fn create_schedule(
        &mut self,
        schedule: Schedule,
        start_seq: Option<u64>,
    ) -> anyhow::Result<Schedule> {
        let tx = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(seq) = start_seq {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT payload FROM schedule_operations WHERE session_id=?1 AND start_seq=?2",
                    params![schedule.session_id.0, seq],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(existing) = existing {
                return Ok(serde_json::from_str(&existing)?);
            }
        }
        let active: bool = tx.query_row(
            "SELECT NOT archived FROM sessions WHERE id=?1",
            [&schedule.session_id.0],
            |row| row.get(0),
        )?;
        anyhow::ensure!(active, "Session is archived");
        let goal = schedule.goal_id.as_ref().map(|id| &id.0);
        if let Some(goal) = goal {
            tx.execute(
                "DELETE FROM schedules WHERE session_id=?1 AND goal_id=?2",
                params![schedule.session_id.0, goal],
            )?;
            tx.execute("UPDATE pending_inputs SET state='settled' WHERE session_id=?1 AND goal_id=?2 AND state='queued'", params![schedule.session_id.0, goal])?;
        }
        let count: u64 = tx.query_row(
            "SELECT COUNT(*) FROM schedules WHERE session_id=?1 AND failure IS NULL",
            [&schedule.session_id.0],
            |row| row.get(0),
        )?;
        anyhow::ensure!(count < 50, "Session already has 50 active schedules");
        let payload = serde_json::to_string(&schedule)?;
        tx.execute(
            "INSERT INTO schedules (id,session_id,due,goal_id,payload) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                schedule.id.0,
                schedule.session_id.0,
                schedule.next_due.timestamp_micros(),
                goal,
                payload
            ],
        )?;
        if let Some(seq) = start_seq {
            tx.execute(
                "INSERT INTO schedule_operations VALUES (?1,?2,?3)",
                params![schedule.session_id.0, seq, payload],
            )?;
        }
        tx.commit()?;
        Ok(schedule)
    }

    pub fn schedules(&self, session: &SessionId) -> anyhow::Result<Vec<Schedule>> {
        Ok(self.schedule_listing(session)?.schedules)
    }

    pub fn schedule_count(&self, session: &SessionId) -> rusqlite::Result<usize> {
        self.0.query_row(
            "SELECT count(*) FROM schedules WHERE session_id=?1 AND failure IS NULL",
            [&session.0],
            |row| row.get(0),
        )
    }

    pub fn schedule_listing(&self, session: &SessionId) -> rusqlite::Result<ScheduleListing> {
        let mut stmt = self.0.prepare(
            "SELECT id,session_id,due,goal_id,payload,failure,missed_at_startup
             FROM schedules WHERE session_id=?1 ORDER BY due,id",
        )?;
        let rows = stmt.query_map([&session.0], ScheduleRow::read)?;
        let mut listing = ScheduleListing::default();
        for row in rows {
            let row = row?;
            if let Some(error) = &row.failure {
                listing.failed_schedules.push(row.failure(error.clone()));
            } else {
                match row.decode() {
                    Ok(schedule) => listing.schedules.push(schedule),
                    Err(error) => listing
                        .failed_schedules
                        .push(row.failure(schedule_error(&error))),
                }
            }
        }
        Ok(listing)
    }

    pub fn delete_schedule(
        &mut self,
        session: &SessionId,
        id: &ScheduleId,
    ) -> rusqlite::Result<bool> {
        Ok(self.0.execute(
            "DELETE FROM schedules WHERE session_id=?1 AND id=?2",
            params![session.0, id.0],
        )? > 0)
    }

    pub fn reconcile_goal(
        &mut self,
        session: &SessionId,
        active: Option<&GoalId>,
    ) -> rusqlite::Result<()> {
        let tx = self.0.transaction()?;
        let active = active.map(|id| &id.0);
        tx.execute("DELETE FROM schedules WHERE session_id=?1 AND goal_id IS NOT NULL AND goal_id IS NOT ?2", params![session.0, active])?;
        tx.execute("UPDATE pending_inputs SET state='settled' WHERE session_id=?1 AND goal_id IS NOT NULL AND goal_id IS NOT ?2 AND state='queued'", params![session.0, active])?;
        tx.commit()
    }

    /// Capture the work already overdue before the daemon starts admitting requests.
    pub fn mark_startup_overdue(&mut self, startup: DateTime<Utc>) -> rusqlite::Result<()> {
        self.0.execute(
            "UPDATE schedules SET missed_at_startup=(due<?1)
             WHERE failure IS NULL AND missed_at_startup != (due<?1)",
            [startup.timestamp_micros()],
        )?;
        Ok(())
    }

    pub fn fire_due(&mut self, now: DateTime<Utc>) -> anyhow::Result<FiringBatch> {
        let tx = self.0.transaction()?;
        let rows = {
            let mut stmt = tx.prepare(
                "SELECT p.id,p.session_id,p.due,p.goal_id,p.payload,p.failure,p.missed_at_startup
                 FROM schedules p JOIN sessions s ON s.id=p.session_id AND s.archived=0
                 WHERE p.failure IS NULL AND p.due<=?1 ORDER BY p.due,p.id LIMIT 32",
            )?;
            let mapped = stmt.query_map([now.timestamp_micros()], ScheduleRow::read)?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut failures = Vec::new();
        let mut count_changed_sessions = std::collections::HashSet::new();
        for row in &rows {
            let prepared = (|| {
                let schedule = row.decode()?;
                let next = schedule
                    .next_after(now)
                    .context("Cannot compute next occurrence")?;
                let input =
                    (!row.missed_at_startup || schedule.catch_up).then(|| schedule.input(next));
                if let Some(input) = &input {
                    validate_input(input)?;
                }
                Ok::<_, anyhow::Error>((schedule, next, input))
            })();
            let (mut schedule, next, input) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    let failure = row.failure(schedule_error(&error));
                    tx.execute(
                        "UPDATE schedules SET failure=?2 WHERE id=?1",
                        params![row.id.0, failure.error],
                    )?;
                    count_changed_sessions.insert(row.session_id.clone());
                    failures.push(failure);
                    continue;
                }
            };
            if let Some(input) = input {
                insert_input(&tx, &input)?;
            }
            if let Some(next) = next {
                schedule.next_due = next;
                tx.execute(
                    "UPDATE schedules SET due=?2,payload=?3,missed_at_startup=0 WHERE id=?1",
                    params![
                        schedule.id.0,
                        next.timestamp_micros(),
                        serde_json::to_string(&schedule)?
                    ],
                )?;
            } else {
                tx.execute("DELETE FROM schedules WHERE id=?1", [&schedule.id.0])?;
                count_changed_sessions.insert(row.session_id.clone());
            }
        }
        tx.commit()?;
        Ok(FiringBatch {
            scanned: rows.len(),
            failures,
            count_changed_sessions,
        })
    }

    pub fn next_due(&self) -> rusqlite::Result<Option<DateTime<Utc>>> {
        let due: Option<i64> = self
            .0
            .query_row(
                "SELECT MIN(p.due) FROM schedules p JOIN sessions s ON s.id=p.session_id AND s.archived=0
                 WHERE p.failure IS NULL", [], |row| row.get(0)
            )?;
        Ok(due.and_then(DateTime::from_timestamp_micros))
    }

    pub fn pending_inputs(&self) -> anyhow::Result<Vec<PendingInput>> {
        let mut stmt = self.0.prepare(
            "SELECT p.id,p.session_id,CAST(p.payload AS BLOB) FROM pending_inputs p
             JOIN sessions s ON s.id=p.session_id AND s.archived=0 AND s.status='idle'
             WHERE p.state='queued' AND p.position=(
                 SELECT position FROM pending_inputs WHERE session_id=p.session_id AND state='queued' ORDER BY position LIMIT 1
             ) ORDER BY p.position LIMIT 32",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut inputs = Vec::new();
        for (id, owner, payload) in rows {
            if let Some(input) = self.decode_input(id, owner, payload)? {
                inputs.push(input)
            }
        }
        Ok(inputs)
    }

    pub fn queued_head(&self, session: &SessionId) -> anyhow::Result<Option<PendingInput>> {
        let row = self.0.query_row(
            "SELECT id,CAST(payload AS BLOB) FROM pending_inputs WHERE session_id=?1 AND state='queued' ORDER BY position LIMIT 1",
            [&session.0], |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?;
        match row {
            Some((id, payload)) => self.decode_input(id, session.0.clone(), payload),
            None => Ok(None),
        }
    }

    fn decode_input(
        &self,
        id: String,
        owner: String,
        payload: Vec<u8>,
    ) -> anyhow::Result<Option<PendingInput>> {
        let decoded = (|| -> anyhow::Result<PendingInput> {
            let input: PendingInput = serde_json::from_slice(&payload)?;
            ensure!(
                input.id.0 == id && input.session_id.0 == owner,
                "Input identity mismatch"
            );
            validate_input(&input)?;
            if let InputSource::Message { id: message, .. } = &input.source {
                ensure!(
                    input.id.0 == format!("input_{}", message.0),
                    "Message reference mismatch"
                );
                let stored = self.message(message)?;
                ensure!(
                    stored.id == *message && stored.to.0 == owner,
                    "Message envelope identity mismatch"
                );
            }
            Ok(input)
        })();
        match decoded {
            Ok(input) => Ok(Some(input)),
            Err(error)
                if matches!(
                    error.downcast_ref::<rusqlite::Error>(),
                    Some(rusqlite::Error::SqliteFailure(..))
                ) =>
            {
                Err(error)
            }
            Err(error) => {
                eprintln!("paperd: settling damaged input {id}: {error}");
                self.0.execute(
                    "UPDATE pending_inputs SET state='settled' WHERE id=? AND state='queued'",
                    [id],
                )?;
                Ok(None)
            }
        }
    }

    /// Enqueue a durable input with a caller-supplied, stable idempotency key.
    /// An archived session settles a new input without admitting a turn.
    pub fn enqueue_input(&mut self, input: &PendingInput) -> anyhow::Result<InputDelivery> {
        let tx = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        insert_input(&tx, input)?;
        let delivery = input_delivery(&tx, &input.session_id, &input.id)?
            .ok_or_else(|| anyhow::anyhow!("Input ID conflicts with an existing input"))?;
        tx.commit()?;
        Ok(delivery)
    }

    pub fn input_delivery(
        &self,
        session: &SessionId,
        id: &InputId,
    ) -> rusqlite::Result<Option<InputDelivery>> {
        input_delivery(&self.0, session, id)
    }

    pub fn acknowledge_input(
        &mut self,
        input: &PendingInput,
        turn: Option<&TurnId>,
    ) -> rusqlite::Result<()> {
        let state = if turn.is_some() {
            "accepted"
        } else {
            "settled"
        };
        self.0.execute(
            "UPDATE pending_inputs SET state=?2,turn_id=?3 WHERE id=?1 AND state='queued'",
            params![input.id.0, state, turn.map(|id| &id.0)],
        )?;
        Ok(())
    }

    pub fn input_queued(&self, input: &PendingInput) -> rusqlite::Result<bool> {
        Ok(self.input_delivery(&input.session_id, &input.id)? == Some(InputDelivery::Queued))
    }
}

fn schedule_error(error: &anyhow::Error) -> String {
    format!("{error:#}").chars().take(512).collect()
}

fn validate_input(input: &PendingInput) -> anyhow::Result<()> {
    anyhow::ensure!(
        input.version == 1
            && input.id.0.starts_with("input_")
            && input.id.0.len() <= 128
            && input
                .id
                .0
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "Invalid durable input ID or version"
    );
    let limit = if matches!(input.source, InputSource::User { .. }) {
        1024 * 1024
    } else {
        128 * 1024
    };
    anyhow::ensure!(
        !input.text.trim().is_empty() && input.text.len() <= limit,
        "Invalid durable input text"
    );
    Ok(())
}

pub(crate) fn insert_input(tx: &Transaction<'_>, input: &PendingInput) -> anyhow::Result<()> {
    validate_input(input)?;
    let (schedule_id, intended_at) = match &input.source {
        InputSource::Schedule {
            schedule_id,
            intended_at,
            ..
        } => (Some(&schedule_id.0), intended_at),
        InputSource::User { intended_at }
        | InputSource::Session { intended_at, .. }
        | InputSource::Message { intended_at, .. }
        | InputSource::Monitor { intended_at, .. } => (None, intended_at),
    };
    let archived: bool = tx.query_row(
        "SELECT archived FROM sessions WHERE id=?1",
        [&input.session_id.0],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO pending_inputs (id,session_id,schedule_id,intended_at,goal_id,payload,state)
         VALUES (?1,?2,?3,?4,?5,?6,?7) ON CONFLICT DO NOTHING",
        params![
            input.id.0,
            input.session_id.0,
            schedule_id,
            intended_at.timestamp_micros(),
            input.source.goal_id().map(|id| &id.0),
            serde_json::to_string(input)?,
            if archived { "settled" } else { "queued" }
        ],
    )?;
    Ok(())
}

fn input_delivery(
    db: &rusqlite::Connection,
    session: &SessionId,
    id: &InputId,
) -> rusqlite::Result<Option<InputDelivery>> {
    db.query_row(
        "SELECT state,turn_id FROM pending_inputs WHERE session_id=?1 AND id=?2",
        params![session.0, id.0],
        |row| {
            let state: String = row.get(0)?;
            match state.as_str() {
                "queued" => Ok(InputDelivery::Queued),
                "accepted" => Ok(InputDelivery::Accepted {
                    turn_id: TurnId(row.get(1)?),
                }),
                "settled" => Ok(InputDelivery::Settled),
                _ => Err(rusqlite::Error::InvalidQuery),
            }
        },
    )
    .optional()
}
