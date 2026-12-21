use crate::{schedule::insert_input, Catalog};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use paper_core::{
    ids::{GoalId, InputId, MessageId, SessionId, WaitId},
    peer::{Claim, Completion, FinishedTask, PeerMessage, PeerSummary, Spawn},
    schedule::{InputSource, PendingInput},
};
use rusqlite::{params, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::path::Path;

impl Catalog {
    pub fn peer_receipt(&self, caller: &SessionId, op: &str) -> Result<Option<Value>> {
        receipt(&self.0, caller, op)
    }

    pub fn send_peer(&mut self, msg: &PeerMessage, op: &str, paths: &[String]) -> Result<Value> {
        let tx = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(result) = receipt(&tx, &msg.from, op)? {
            return Ok(result);
        }
        let archived: bool = tx.query_row(
            "SELECT archived FROM sessions WHERE id=?",
            [&msg.to.0],
            |r| r.get(0),
        )?;
        if let Some(reply) = &msg.reply_to {
            ensure!(
                tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM messages WHERE id=? AND sender=? AND recipient=?)",
                    params![reply.0, msg.to.0, msg.from.0],
                    |r| r.get::<_, bool>(0)
                )?,
                "Reply target is outside the conversation"
            );
        }
        let digest = blake3::hash(&serde_json::to_vec(&(
            &msg.to,
            &msg.reply_to,
            msg.summary.trim(),
            msg.body.trim(),
            paths,
        ))?);
        let now = msg.at.timestamp_micros();
        let duplicate:Option<String>=tx.query_row(
            "SELECT id FROM messages WHERE sender=? AND at>? AND digest=? ORDER BY at DESC LIMIT 1",
            params![msg.from.0,now-5_000_000,digest.as_bytes().as_slice()], |row|row.get(0)
        ).optional()?;
        let pair = if msg.from.0 < msg.to.0 {
            (&msg.from.0, &msg.to.0)
        } else {
            (&msg.to.0, &msg.from.0)
        };
        let automated = msg.origin == "model";
        let count: i64 = tx
            .query_row("SELECT count FROM exchanges WHERE a=? AND b=?", pair, |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(0);
        let recent: usize = tx.query_row(
            "SELECT count(*) FROM messages WHERE sender=? AND at>? AND length(digest)>0",
            params![msg.from.0, now - 60_000_000],
            |row| row.get(0),
        )?;
        let result = if archived {
            json!({"disposition":"archived"})
        } else if let Some(id) = duplicate {
            json!({"disposition":"duplicate","id":id})
        } else if inbox_full(&tx, &msg.to)? {
            json!({"disposition":"queue_full"})
        } else if automated && count >= 8 {
            json!({"disposition":"loop_drop"})
        } else if recent >= 30 {
            json!({"disposition":"rate_limited"})
        } else {
            queue_message(&tx, msg, digest.as_bytes())?;
            tx.execute(
                "INSERT OR REPLACE INTO exchanges VALUES(?,?,?)",
                params![pair.0, pair.1, if automated { count + 1 } else { 0 }],
            )?;
            json!({"disposition":"queued","id":msg.id})
        };
        tx.execute(
            "INSERT INTO peer_receipts VALUES(?,?,?)",
            params![msg.from.0, op, result.to_string()],
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub fn reset_exchanges(&self, session: &SessionId) -> Result<()> {
        self.0
            .execute("DELETE FROM exchanges WHERE a=?1 OR b=?1", [&session.0])?;
        Ok(())
    }

    pub fn message(&self, id: &MessageId) -> Result<PeerMessage> {
        let row: String =
            self.0
                .query_row("SELECT envelope FROM messages WHERE id=?", [&id.0], |r| {
                    r.get(0)
                })?;
        Ok(serde_json::from_str(&row)?)
    }

    pub fn peer_list(&self, args: &Value, now: DateTime<Utc>) -> Result<Value> {
        let limit = args
            .get("limit")
            .map(|v| v.as_u64().context("Invalid limit"))
            .transpose()?
            .unwrap_or(50)
            .clamp(1, 100);
        let mut stmt=self.0.prepare("SELECT metadata,repo,current_tool FROM sessions LEFT JOIN peer_projection ON session=id
            WHERE archived=0 AND id>?1 AND (?2 IS NULL OR cwd=?2) AND (?3 IS NULL OR repo=?3)
              AND (?4 IS NULL OR parent=?4) AND (?5 IS NULL OR status=?5)
              AND (?6 IS NULL OR instr(name,?6)>0) ORDER BY id LIMIT ?7")?;
        let mut rows = stmt.query(params![
            args["after"].as_str().unwrap_or(""),
            args["cwd"].as_str(),
            args["repo"].as_str(),
            args["parent"].as_str(),
            args["status"].as_str(),
            args["name"].as_str(),
            limit + 1
        ])?;
        let mut peers = Vec::new();
        while let Some(row) = rows.next()? {
            let m: paper_core::session::SessionMeta =
                serde_json::from_str(&row.get::<_, String>(0)?)?;
            let repo: Option<String> = row.get(1)?;
            let claims = self.live_claims(Some(&m.id.0), now)?;
            let repo_name = repo
                .as_ref()
                .and_then(|p| Path::new(p).file_name())
                .and_then(|n| n.to_str())
                .map(str::to_owned);
            peers.push(PeerSummary {
                id: m.id,
                name: m.name,
                cwd: m.cwd,
                repo,
                repo_name,
                parent: m.policy.and_then(|p| p.parent),
                status: m.status,
                current_tool: row.get(2)?,
                last_activity: m.updated_at,
                claims,
            });
        }
        let next = if peers.len() > limit as usize {
            peers.pop();
            peers.last().map(|v| &v.id)
        } else {
            None
        };
        Ok(json!({"agents":peers,"next":next}))
    }

    pub fn live_claims(&self, owner: Option<&str>, now: DateTime<Utc>) -> Result<Vec<Claim>> {
        let mut stmt=self.0.prepare("SELECT id,owner,path,kind,mode,activity,expiry FROM claims WHERE expiry>? AND (?2 IS NULL OR owner=?2) ORDER BY path,owner")?;
        let rows = stmt.query_map(params![now.timestamp_micros(), owner], |r| {
            let time = |idx| {
                DateTime::from_timestamp_micros(r.get(idx)?).ok_or(rusqlite::Error::InvalidQuery)
            };
            Ok(Claim {
                id: paper_core::ids::ClaimId(r.get(0)?),
                owner: SessionId(r.get(1)?),
                path: r.get(2)?,
                kind: r.get(3)?,
                mode: r.get(4)?,
                activity: time(5)?,
                expiry: time(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn claim(
        &self,
        id: &str,
        owner: &SessionId,
        path: &str,
        kind: &str,
        mode: &str,
        now: DateTime<Utc>,
        expiry: DateTime<Utc>,
    ) -> Result<String> {
        self.0.execute(
            "DELETE FROM claims WHERE expiry<=?",
            [now.timestamp_micros()],
        )?;
        Ok(self.0.query_row("INSERT INTO claims VALUES(?,?,?,?,?,?,?) ON CONFLICT(owner,path) DO UPDATE SET kind=excluded.kind,mode=excluded.mode,activity=excluded.activity,expiry=excluded.expiry RETURNING id",params![id,owner.0,path,kind,mode,now.timestamp_micros(),expiry.timestamp_micros()],|r|r.get(0))?)
    }
    pub fn release_claim(&self, owner: &SessionId, id: &str) -> Result<bool> {
        Ok(self.0.execute(
            "DELETE FROM claims WHERE owner=? AND id=?",
            params![owner.0, id],
        )? > 0)
    }
}

fn inbox_full(tx: &Transaction<'_>, to: &SessionId) -> Result<bool> {
    Ok(tx.query_row("SELECT count(*)>=100 FROM pending_inputs WHERE session_id=? AND state='queued' AND id GLOB 'input_msg_*'",[&to.0],|r|r.get(0))?)
}

fn queue_message(tx: &Transaction<'_>, msg: &PeerMessage, digest: &[u8]) -> Result<()> {
    tx.execute(
        "INSERT INTO messages VALUES(?,?,?,?,?,?)",
        params![
            msg.id.0,
            msg.from.0,
            msg.to.0,
            msg.at.timestamp_micros(),
            digest,
            serde_json::to_string(msg)?
        ],
    )?;
    insert_input(
        tx,
        &PendingInput {
            version: 1,
            id: InputId(format!("input_{}", msg.id.0)),
            session_id: msg.to.clone(),
            text: msg.id.0.clone(),
            source: InputSource::Message {
                display_only: msg.origin == "wait"
                    && msg
                        .completion
                        .as_ref()
                        .is_some_and(|notice| notice.turn_id.is_none()),
                goal_id: None,
                id: msg.id.clone(),
                intended_at: msg.at,
            },
        },
    )
}

impl Catalog {
    pub fn reserve_spawn(
        &mut self,
        caller: &SessionId,
        op: &str,
        spawn: &Spawn,
    ) -> Result<(Spawn, bool)> {
        self.0.execute("INSERT INTO spawns(child,parent,operation,payload) VALUES(?,?,?,?) ON CONFLICT(parent,operation) DO NOTHING",params![spawn.child.0,caller.0,op,serde_json::to_string(spawn)?])?;
        self.spawn_receipt(caller, op)?
            .context("Missing reserved child")
    }

    pub fn fail_spawn(&self, child: &SessionId, reason: &str) -> Result<()> {
        self.0.execute(
            "UPDATE spawns SET failure=? WHERE child=? AND ready=0",
            params![reason, child.0],
        )?;
        Ok(())
    }

    pub fn spawn_receipt(&self, caller: &SessionId, op: &str) -> Result<Option<(Spawn, bool)>> {
        let row: Option<(String, bool, Option<String>)> = self
            .0
            .query_row(
                "SELECT payload,ready,failure FROM spawns WHERE parent=? AND operation=?",
                params![caller.0, op],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((payload, ready, failure)) = row else {
            return Ok(None);
        };
        if let Some(reason) = failure {
            anyhow::bail!("{reason}");
        }
        Ok(Some((serde_json::from_str(&payload)?, ready)))
    }
    pub fn pending_spawns(&self) -> Result<Vec<Spawn>> {
        let mut stmt = self
            .0
            .prepare("SELECT payload FROM spawns WHERE ready=0 AND failure IS NULL")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
    pub fn start_child(&mut self, spawn: &Spawn) -> Result<()> {
        let tx = self.0.transaction()?;
        insert_input(
            &tx,
            &PendingInput {
                version: 1,
                id: InputId(format!("input_task_{}", spawn.child.0)),
                session_id: spawn.child.clone(),
                text: spawn.prompt.clone(),
                source: InputSource::Session {
                    origin: spawn
                        .policy
                        .parent
                        .clone()
                        .context("Missing spawn parent")?,
                    intended_at: spawn.at,
                },
            },
        )?;
        tx.execute("UPDATE spawns SET ready=1 WHERE child=?", [&spawn.child.0])?;
        tx.commit()?;
        Ok(())
    }

    pub fn subscribe(
        &mut self,
        caller: &SessionId,
        target: &SessionId,
        id: WaitId,
        op: &str,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        let tx = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(result) = receipt(&tx, caller, op)? {
            return Ok(result);
        }
        let turn: Option<String> = tx.query_row(
            "SELECT coalesce(json_extract(recovery,'$.active.id'),(SELECT 'turn_task_'||s.id FROM pending_inputs WHERE session_id=s.id AND id='input_task_'||s.id AND state='queued')) FROM sessions s WHERE s.id=?",
            [&target.0],
            |r| r.get(0),
        )?;
        let pending:Option<String>=tx.query_row(
            "SELECT id FROM waits WHERE caller=? AND target=? AND turn=? AND state='pending' ORDER BY rowid LIMIT 1",
            params![caller.0,target.0,turn],|r|r.get(0)
        ).optional()?;
        let id = if let Some(existing) = pending {
            WaitId(existing)
        } else {
            tx.execute(
                "INSERT INTO waits(id,caller,target,turn,operation) VALUES(?,?,?,?,?)",
                params![id.0, caller.0, target.0, turn, op],
            )?;
            id
        };
        if turn.is_none() {
            let msg = PeerMessage {
                id: MessageId(format!("msg_{}", id.0)),
                from: target.clone(),
                to: caller.clone(),
                origin: "wait".into(),
                summary: "Peer is idle".into(),
                completion: Some(Completion {
                    turn_id: None,
                    outcome: None,
                    finished_at: now,
                    waits: vec![id.clone()],
                }),
                body: format!("Subscription {} satisfied at {}", id.0, now),
                reply_to: None,
                at: now,
            };
            obligation(&tx, &msg, None)?;
            tx.execute("DELETE FROM waits WHERE id=?", [&id.0])?;
        }
        let mut result = json!({"id":id,"turn_id":turn,"immediate":turn.is_none()});
        if turn.is_none() {
            result["notice"] = json!({"status":"idle","finished_at":now,"target":target});
        } else {
            result["guidance"]=json!("End your turn now. Paper will wake you when this peer turn finishes. No polling or shell sleep is needed.");
        }
        tx.execute(
            "INSERT INTO peer_receipts VALUES(?,?,?)",
            params![caller.0, op, result.to_string()],
        )?;
        tx.commit()?;
        Ok(result)
    }

    pub fn finish_peer(&mut self, source: &SessionId, task: &FinishedTask) -> Result<()> {
        let tx = self.0.transaction()?;
        let mut stmt = tx.prepare(
            "SELECT id,caller FROM waits WHERE target=? AND turn=? AND state='pending' ORDER BY caller,id",
        )?;
        let mut waits = stmt
            .query_map(params![source.0, task.turn.0], |r| {
                Ok((r.get::<_, String>(0)?, SessionId(r.get(1)?)))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        let outcome = serde_json::to_value(&task.outcome)?;
        let status = format!(
            "{} · {} · {}",
            task.turn.0,
            outcome.as_str().unwrap_or("finished"),
            task.at
        );
        // A parent can request a follow-up with agent.send. Only its direct
        // messages get a threaded result. A wait, completion, unrelated peer
        // or manual child prompt must never cause an automatic reply.
        let initial = task.submission == Some(format!("input_task_{}", source.0));
        let follow_up = task
            .submission
            .as_deref()
            .and_then(|id| id.strip_prefix("input_"))
            .filter(|id| id.starts_with("msg_"));
        if initial || follow_up.is_some() {
            let payload: Option<String> = tx
                .query_row(
                    "SELECT s.payload FROM spawns s WHERE s.child=?1 AND
                     (?2 IS NULL OR EXISTS (
                        SELECT 1 FROM messages m WHERE m.id=?2 AND m.sender=s.parent
                        AND m.recipient=s.child AND json_extract(m.envelope,'$.origin') IN ('model','user')
                     ))",
                    params![source.0, follow_up],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(payload) = payload {
                let spawn: Spawn = serde_json::from_str(&payload)?;
                let parent = spawn.policy.parent.context("Missing spawn parent")?;
                let mut body = format!("{status}\n{}", task.text);
                let mut satisfied = Vec::new();
                waits.retain(|(id, caller)| {
                    if caller == &parent && satisfied.len() < 16 {
                        satisfied.push(WaitId(id.clone()));
                        body.push_str(&format!("\nSatisfied wait {id}"));
                        false
                    } else {
                        true
                    }
                });
                let msg = PeerMessage {
                    id: MessageId(format!("msg_result_{}_{}", source.0, task.turn.0)),
                    from: source.clone(),
                    to: parent,
                    completion: Some(Completion {
                        turn_id: Some(task.turn.clone()),
                        outcome: Some(task.outcome.clone()),
                        finished_at: task.at,
                        waits: satisfied,
                    }),
                    origin: "result".into(),
                    summary: format!("Child task {}", outcome.as_str().unwrap_or("finished")),
                    body,
                    reply_to: follow_up.map(|id| MessageId(id.into())),
                    at: task.at,
                };
                let goal = if initial { spawn.goal.as_ref() } else { None };
                obligation(&tx, &msg, goal)?;
            }
        }
        // Older catalogs can contain distinct subscription IDs for the same observed turn.
        for group in waits.chunk_by(|a, b| a.1 == b.1) {
            let (id, caller) = &group[0];
            let msg = PeerMessage {
                id: MessageId(format!("msg_{id}")),
                from: source.clone(),
                to: caller.clone(),
                origin: "wait".into(),
                summary: format!("Peer finished · {id}"),
                completion: Some(Completion {
                    turn_id: Some(task.turn.clone()),
                    outcome: Some(task.outcome.clone()),
                    finished_at: task.at,
                    waits: group.iter().map(|(id, _)| WaitId(id.clone())).collect(),
                }),
                body: status.clone(),
                reply_to: None,
                at: task.at,
            };
            obligation(&tx, &msg, None)?;
        }
        tx.execute(
            "DELETE FROM waits WHERE target=? AND turn=? AND state='pending'",
            params![source.0, task.turn.0],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn finish_archived_child(&mut self, meta: &paper_core::session::SessionMeta) -> Result<()> {
        if meta
            .policy
            .as_ref()
            .and_then(|p| p.parent.as_ref())
            .is_none()
        {
            return Ok(());
        }
        let task_id = format!("input_task_{}", meta.id.0);
        let settled: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_inputs WHERE id=? AND state='settled')",
            [&task_id],
            |r| r.get(0),
        )?;
        if settled {
            self.finish_peer(
                &meta.id,
                &FinishedTask {
                    turn: paper_core::ids::TurnId(format!("turn_task_{}", meta.id.0)),
                    submission: Some(task_id),
                    outcome: paper_core::event::Outcome::Cancelled,
                    text: "Child archived before starting its task".into(),
                    at: meta.updated_at,
                },
            )?;
        }
        Ok(())
    }

    pub fn expire_claims(&self, now: DateTime<Utc>) -> Result<()> {
        self.0.execute("DELETE FROM claims WHERE expiry<=? OR owner NOT IN (SELECT id FROM sessions WHERE archived=0)",[now.timestamp_micros()])?;
        Ok(())
    }

    pub fn dispatch_notices(&mut self) -> Result<()> {
        let mut stmt = self.0.prepare(
            "SELECT n.rowid FROM notices n JOIN sessions s ON s.id=n.recipient
            WHERE n.state='pending' AND (s.archived OR (
                SELECT count(*) FROM pending_inputs p
                WHERE p.session_id=n.recipient AND p.state='queued' AND p.id GLOB 'input_msg_*'
            )<100) ORDER BY n.rowid LIMIT 32",
        )?;
        let rows = stmt
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        for row in rows {
            let tx = self.0.transaction()?;
            match dispatch_notice(&tx, row) {
                Ok(()) => tx.commit()?,
                Err(error) => {
                    // Storage failures remain retryable. Invalid data and constraint collisions
                    // belong to this notice, including failures after the envelope insert.
                    if let Some(db) = error.downcast_ref::<rusqlite::Error>() {
                        match db {
                            rusqlite::Error::InvalidColumnType(..)
                            | rusqlite::Error::FromSqlConversionFailure(..) => {}
                            rusqlite::Error::SqliteFailure(code, _)
                                if code.code == rusqlite::ErrorCode::ConstraintViolation => {}
                            _ => return Err(error),
                        }
                    }
                    tx.rollback()?;
                    self.0.execute(
                        "UPDATE notices SET state='failed' WHERE rowid=? AND state='pending'",
                        [row],
                    )?;
                    eprintln!("paperd: failed completion notice row {row}: {error}");
                }
            }
        }
        Ok(())
    }
}

fn dispatch_notice(tx: &Transaction<'_>, row: i64) -> Result<()> {
    let notice=tx.query_row(
        "SELECT n.id,n.recipient,n.envelope,n.goal,s.archived FROM notices n JOIN sessions s ON s.id=n.recipient WHERE n.rowid=? AND n.state='pending'",
        [row],|r|Ok((r.get::<_,String>(0)?,SessionId(r.get(1)?),r.get::<_,String>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,bool>(4)?))
    ).optional()?;
    let Some((id, recipient, envelope, goal, archived)) = notice else {
        return Ok(());
    };
    if !archived {
        if inbox_full(tx, &recipient)? {
            return Ok(());
        }
        let msg: PeerMessage = serde_json::from_str(&envelope)?;
        ensure!(
            msg.id.0 == id
                && msg.to == recipient
                && msg.completion.is_some()
                && matches!(msg.origin.as_str(), "result" | "wait"),
            "Completion envelope does not match notice"
        );
        queue_message(tx, &msg, &[])?;
        if let Some(goal) = goal {
            tx.execute("UPDATE pending_inputs SET payload=json_set(payload,'$.source.goal_id',?) WHERE id=?",params![goal,format!("input_{id}")])?;
        }
    }
    tx.execute(
        "UPDATE notices SET state=?,envelope='{}' WHERE rowid=?",
        params![if archived { "settled" } else { "queued" }, row],
    )?;
    Ok(())
}

fn obligation(tx: &Transaction<'_>, msg: &PeerMessage, goal: Option<&GoalId>) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO notices(id,recipient,envelope,goal) VALUES(?,?,?,?)",
        params![
            msg.id.0,
            msg.to.0,
            serde_json::to_string(msg)?,
            goal.map(|g| &g.0)
        ],
    )?;
    Ok(())
}

fn receipt(db: &rusqlite::Connection, caller: &SessionId, op: &str) -> Result<Option<Value>> {
    let row: Option<String> = db
        .query_row(
            "SELECT result FROM peer_receipts WHERE caller=? AND operation=?",
            params![caller.0, op],
            |r| r.get(0),
        )
        .optional()?;
    row.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn roots(dir: &Path) -> Catalog {
        let catalog = Catalog::open(dir).unwrap();
        for id in ["a", "b", "c", "d", "e", "f"] {
            catalog.0.execute("INSERT INTO sessions(id,name,cwd,model,provider,status,archived,created_at,updated_at,indexed_seq,indexed_offset,metadata) VALUES(?1,?1,'/','m','p','idle',0,'','',0,0,'{}')",[id]).unwrap();
        }
        catalog
    }
    fn msg(n: usize, from: &str, to: &str, at: DateTime<Utc>) -> PeerMessage {
        PeerMessage {
            id: MessageId(format!("msg_{n}")),
            from: SessionId(from.into()),
            to: SessionId(to.into()),
            summary: "Summary".into(),
            body: format!("Body {n}"),
            reply_to: None,
            completion: None,
            origin: "user".into(),
            at,
        }
    }
    fn race(dir: &Path, messages: [PeerMessage; 2]) -> Vec<Value> {
        let gate = Arc::new(Barrier::new(2));
        std::thread::scope(|scope| {
            messages
                .into_iter()
                .map(|msg| {
                    let gate = gate.clone();
                    scope.spawn(move || {
                        let mut catalog = Catalog::open(dir).unwrap();
                        gate.wait();
                        catalog.send_peer(&msg, &msg.id.0, &[]).unwrap()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        })
    }

    #[test]
    fn restart_isolates_bad_notices_and_rolls_back_partial_delivery() {
        let root = tempfile::tempdir().unwrap();
        let mut catalog = roots(root.path());
        for caller in ["a", "b", "c", "d", "e"] {
            catalog
                .subscribe(
                    &SessionId(caller.into()),
                    &SessionId("f".into()),
                    WaitId(caller.into()),
                    caller,
                    Utc::now(),
                )
                .unwrap();
        }
        catalog.0.execute_batch("UPDATE notices SET envelope='{' WHERE recipient='a';
            UPDATE notices SET envelope=json_set(envelope,'$.to','f') WHERE recipient='b';
            UPDATE notices SET id='msg_!',envelope=json_set(envelope,'$.id','msg_!') WHERE recipient='c';
            UPDATE notices SET envelope=x'ff' WHERE recipient='d';").unwrap();
        drop(catalog);
        for _ in 0..2 {
            let mut catalog = Catalog::open(root.path()).unwrap();
            catalog.dispatch_notices().unwrap();
            for (sql, expected) in [
                ("SELECT count(*) FROM notices WHERE state='failed'", 4),
                (
                    "SELECT count(*) FROM notices WHERE state='queued' AND recipient='e'",
                    1,
                ),
                ("SELECT count(*) FROM messages", 1),
                (
                    "SELECT count(*) FROM pending_inputs WHERE session_id='e'",
                    1,
                ),
            ] {
                assert_eq!(
                    catalog
                        .0
                        .query_row(sql, [], |r| r.get::<_, usize>(0))
                        .unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn waits_reuse_the_observed_turn_across_reopen_and_keep_each_operation_receipt() {
        let root = tempfile::tempdir().unwrap();
        let mut catalog = roots(root.path());
        catalog
            .0
            .execute(
                "UPDATE sessions SET recovery=? WHERE id='b'",
                [r#"{"active":{"id":"one"}}"#],
            )
            .unwrap();
        let caller = SessionId("a".into());
        let target = SessionId("b".into());
        let subscribe = |cat: &mut Catalog, who: &SessionId, key: &str| {
            cat.subscribe(who, &target, WaitId(key.into()), key, Utc::now())
                .unwrap()
        };
        let first = subscribe(&mut catalog, &caller, "first");
        drop(catalog);
        let mut catalog = Catalog::open(root.path()).unwrap();
        assert_eq!(subscribe(&mut catalog, &caller, "second"), first);
        assert_ne!(
            subscribe(&mut catalog, &SessionId("c".into()), "other")["id"],
            first["id"]
        );
        catalog.0.execute("INSERT INTO waits(id,caller,target,turn,operation) VALUES('legacy','a','b','one','legacy')",[]).unwrap();
        catalog
            .finish_peer(
                &target,
                &FinishedTask {
                    turn: paper_core::ids::TurnId("one".into()),
                    submission: None,
                    outcome: paper_core::event::Outcome::Success,
                    text: "ok".into(),
                    at: Utc::now(),
                },
            )
            .unwrap();
        assert_eq!(
            catalog
                .0
                .query_row("SELECT count(*) FROM notices", [], |r| r.get::<_, usize>(0))
                .unwrap(),
            2
        );
        catalog
            .0
            .execute(
                "UPDATE sessions SET recovery=? WHERE id='b'",
                [r#"{"active":{"id":"two"}}"#],
            )
            .unwrap();
        assert_eq!(subscribe(&mut catalog, &caller, "second"), first);
        assert_ne!(subscribe(&mut catalog, &caller, "next")["id"], first["id"]);
    }

    #[test]
    fn duplicate_rate_and_hundredth_slot_are_transactional() {
        let root = tempfile::tempdir().unwrap();
        let mut catalog = roots(root.path());
        let at = Utc::now();
        let first = msg(0, "a", "b", at);
        let mut duplicate = first.clone();
        duplicate.id = MessageId("msg_duplicate".into());
        let pair = race(root.path(), [first.clone(), duplicate]);
        assert_eq!(pair[0]["id"], pair[1]["id"]);
        assert_ne!(pair[0]["disposition"], pair[1]["disposition"]);
        for n in 1..99 {
            let from = ["a", "c", "d", "e"][n / 30];
            let msg = msg(n, from, "b", at);
            assert_eq!(
                catalog.send_peer(&msg, &msg.id.0, &[]).unwrap()["disposition"],
                "queued"
            );
        }
        assert_eq!(
            catalog
                .send_peer(&msg(150, "a", "b", at), "limited", &[])
                .unwrap()["disposition"],
            "rate_limited"
        );
        let pair = race(
            root.path(),
            [msg(100, "e", "b", at), msg(101, "f", "b", at)],
        );
        assert!(pair.iter().any(|r| r["disposition"] == "queued"));
        assert!(pair.iter().any(|r| r["disposition"] == "queue_full"));
        drop(catalog);
        let mut catalog = Catalog::open(root.path()).unwrap();
        let later = at + chrono::Duration::minutes(10);
        let mut retry = first.clone();
        retry.at = later;
        assert_eq!(
            catalog.send_peer(&retry, &first.id.0, &[]).unwrap()["id"],
            catalog
                .peer_receipt(&first.from, &first.id.0)
                .unwrap()
                .unwrap()["id"]
        );
        let waiting = catalog
            .subscribe(
                &SessionId("b".into()),
                &SessionId("a".into()),
                WaitId("wait_full".into()),
                "watch",
                later,
            )
            .unwrap();
        assert_eq!(waiting["immediate"], true);
        catalog.dispatch_notices().unwrap();
        assert_eq!(
            catalog
                .0
                .query_row("SELECT state FROM notices", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "pending"
        );
        let head = catalog
            .queued_head(&SessionId("b".into()))
            .unwrap()
            .unwrap();
        catalog.acknowledge_input(&head, None).unwrap();
        catalog.dispatch_notices().unwrap();
        assert_eq!(
            catalog
                .0
                .query_row("SELECT state FROM notices", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "queued"
        );
    }

    #[test]
    fn automated_replies_are_bounded_across_restart_and_reset_on_user_input() {
        let root = tempfile::tempdir().unwrap();
        let mut catalog = roots(root.path());
        let mut reply = None;
        for i in 0..9 {
            let (from, to) = if i % 2 == 0 { ("a", "b") } else { ("b", "a") };
            let mut msg = msg(i, from, to, Utc::now());
            msg.origin = "model".into();
            msg.reply_to = reply.take();
            let result = catalog.send_peer(&msg, &msg.id.0, &[]).unwrap();
            if i == 8 {
                assert_eq!(result["disposition"], "loop_drop")
            } else {
                assert_eq!(result["disposition"], "queued")
            }
            reply = Some(msg.id);
            drop(catalog);
            catalog = Catalog::open(root.path()).unwrap();
        }
        catalog.reset_exchanges(&SessionId("a".into())).unwrap();
        let mut next = msg(10, "a", "b", Utc::now());
        next.origin = "model".into();
        assert_eq!(
            catalog.send_peer(&next, "again", &[]).unwrap()["disposition"],
            "queued"
        );
    }

    #[test]
    fn populated_v5_migration_preserves_queued_input_and_view_preference() {
        let root = tempfile::tempdir().unwrap();
        let mut catalog = roots(root.path());
        let input = PendingInput {
            version: 1,
            id: InputId("input_legacy".into()),
            session_id: SessionId("a".into()),
            text: "Existing work".into(),
            source: InputSource::Session {
                origin: SessionId("b".into()),
                intended_at: Utc::now(),
            },
        };
        catalog.enqueue_input(&input).unwrap();
        catalog.preference(&input.session_id, "card", true).unwrap();
        catalog.0.execute_batch("DROP TABLE messages; DROP TABLE peer_receipts; DROP TABLE exchanges; DROP TABLE claims; DROP TABLE waits; DROP TABLE spawns; DROP TABLE peer_projection; DROP TABLE notices; PRAGMA user_version=5").unwrap();
        drop(catalog);
        for _ in 0..2 {
            let catalog = Catalog::open(root.path()).unwrap();
            assert_eq!(
                catalog
                    .queued_head(&input.session_id)
                    .unwrap()
                    .unwrap()
                    .text,
                input.text
            );
            assert!(catalog.preferences(&input.session_id).unwrap()["card"]);
            assert_eq!(
                catalog
                    .0
                    .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                9
            );
        }
    }
}
