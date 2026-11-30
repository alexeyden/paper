use chrono::{DateTime, Utc};
use paper_core::{
    event::Event,
    ids::{ScheduleId, TurnId},
    rpc::RpcError,
    schedule::{Schedule, ScheduleRequest},
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::session::{storage_error, Session};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Delete {
    id: ScheduleId,
}

impl Session {
    pub(super) fn schedule_operation(
        &mut self,
        method: &str,
        args: Value,
        start_seq: Option<u64>,
    ) -> Result<Value, RpcError> {
        let id = self.stored.meta.id.clone();
        let turn = start_seq.and_then(|_| self.active_id().cloned());
        match method {
            "schedule.create" => {
                if let Some(schedule) = self.schedule_receipt(start_seq)? {
                    return Ok(json!(schedule));
                }
                let request: ScheduleRequest = serde_json::from_value(args).map_err(invalid)?;
                let schedule = request
                    .prepare(id, (self.settings.clock)())
                    .map_err(invalid)?;
                self.persist_schedule(schedule, start_seq, turn)
            }
            "schedule.delete" => {
                let request: Delete = serde_json::from_value(args).map_err(invalid)?;
                let deleted = self
                    .catalog
                    .lock()
                    .expect("catalog")
                    .delete_schedule(&id, &request.id)
                    .map_err(storage_error)?;
                if deleted {
                    self.append(
                        turn,
                        Event::ScheduleChanged {
                            id: request.id,
                            schedule: None,
                        },
                    )?;
                }
                self.settings.dispatch.notify_one();
                Ok(json!({"deleted": deleted}))
            }
            _ => Err(RpcError::new(-32601, "Unknown schedule operation")),
        }
    }

    pub(super) fn schedule_receipt(
        &self,
        start_seq: Option<u64>,
    ) -> Result<Option<Schedule>, RpcError> {
        match start_seq {
            Some(seq) => self
                .catalog
                .lock()
                .expect("catalog")
                .schedule_operation(&self.stored.meta.id, seq)
                .map_err(storage_error),
            None => Ok(None),
        }
    }

    pub(super) fn persist_schedule(
        &mut self,
        schedule: Schedule,
        start_seq: Option<u64>,
        turn: Option<TurnId>,
    ) -> Result<Value, RpcError> {
        let schedule = self
            .catalog
            .lock()
            .expect("catalog")
            .create_schedule(schedule, start_seq)
            .map_err(invalid)?;
        self.append(
            turn,
            Event::ScheduleChanged {
                id: schedule.id.clone(),
                schedule: Some(schedule.clone()),
            },
        )?;
        self.settings.dispatch.notify_one();
        Ok(json!(schedule))
    }
}

pub(super) fn invalid(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(-32602, error.to_string())
}

pub type Clock = std::sync::Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;
