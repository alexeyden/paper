use crate::{
    schedule::invalid,
    session::{storage_error, Session},
};
use chrono::{DateTime, Utc};
use paper_core::{
    event::Event,
    ids::GoalId,
    rpc::RpcError,
    schedule::{ScheduleRequest, TriggerKind},
    work::{Goal, GoalStatus, TodoItem, TodoStatus},
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteTodo {
    items: Vec<TodoItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateTodo {
    id: String,
    text: Option<String>,
    status: Option<TodoStatus>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum GoalAction {
    Get,
    Set,
    Complete,
    Clear,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalRequest {
    action: GoalAction,
    text: Option<String>,
    token_budget: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wake {
    at: DateTime<Utc>,
    prompt: String,
}

impl Session {
    pub(super) fn work_operation(
        &mut self,
        method: &str,
        args: Value,
        start_seq: Option<u64>,
    ) -> Result<Value, RpcError> {
        let turn = start_seq.and_then(|_| self.active_id().cloned());
        if self.stored.meta.archived
            && !matches!(method, "session.info" | "todo.list" | "session.goal")
        {
            return Err(invalid("Session is archived"));
        }
        match method {
            "todo.list" => Ok(json!({"items":self.stored.todos()})),
            "todo.write" | "todo.update" => {
                let items = if method == "todo.write" {
                    serde_json::from_value::<WriteTodo>(args)
                        .map_err(invalid)?
                        .items
                } else {
                    let args: UpdateTodo = serde_json::from_value(args).map_err(invalid)?;
                    if args.status.is_none() && args.text.is_none() {
                        return Err(invalid("Provide text or status to update"));
                    }
                    let mut items = self.stored.todos().to_vec();
                    let item = items
                        .iter_mut()
                        .find(|item| item.id == args.id)
                        .ok_or_else(|| invalid("Unknown todo ID"))?;
                    if let Some(text) = args.text {
                        item.text = text;
                    }
                    if let Some(status) = args.status {
                        item.status = status;
                    }
                    items
                };
                let unique: std::collections::HashSet<_> =
                    items.iter().map(|item| &item.id).collect();
                if items.len() > 100
                    || unique.len() != items.len()
                    || items.iter().any(|item| {
                        item.id.trim().is_empty()
                            || item.id.len() > 128
                            || item.text.trim().is_empty()
                            || item.text.len() > 2048
                    })
                {
                    return Err(invalid(
                        "Expected up to 100 todos with distinct IDs and nonempty text",
                    ));
                }
                self.append(turn, Event::TodoChanged { version: 1, items })?;
                Ok(json!({"items":self.stored.todos()}))
            }
            "session.preset" => {
                if start_seq.is_some() {
                    return Err(invalid("Only the user can change presets"));
                }
                let account = self.stored.meta.route.account.clone();
                let Some(name) = args.get("name") else {
                    let presets = self
                        .settings
                        .presets
                        .keys()
                        .map(|name| self.settings.preset(name, account.clone()))
                        .collect::<anyhow::Result<Vec<_>>>()
                        .map_err(invalid)?;
                    return Ok(json!({"presets":presets}));
                };
                if self.active_id().is_some() || self.stored.waiting().is_some() {
                    return Err(invalid("Preset changes require an idle session"));
                }
                let name = name
                    .as_str()
                    .ok_or_else(|| invalid("Expected preset name"))?;
                let preset = if name == "off" {
                    None
                } else {
                    let preset = self.settings.preset(name, account).map_err(invalid)?;
                    self.settings.validate_preset(&preset).map_err(invalid)?;
                    Some(Box::new(preset))
                };
                self.append(None, Event::SessionPreset(preset))?;
                Ok(json!({"name":name}))
            }
            "session.effort" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Request {
                    effort: Option<paper_core::route::Effort>,
                }
                let Request { effort } = serde_json::from_value(args).map_err(invalid)?;
                if let Some(effort) = effort {
                    if self.active_id().is_some() || self.stored.waiting().is_some() {
                        return Err(invalid("Effort changes require an idle session"));
                    }
                    if effort != self.stored.meta.effort {
                        self.append(None, Event::SessionEffort(effort))?;
                    }
                }
                Ok(json!({"effort": self.stored.meta.effort}))
            }
            "session.model" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Model {
                    model: Option<String>,
                    task_class: Option<paper_core::route::TaskClass>,
                    auth: Option<paper_core::route::AuthMode>,
                    account: Option<String>,
                }
                if self.active_id().is_some() || self.stored.waiting().is_some() {
                    return Err(invalid("Model changes require an idle session"));
                }
                let Model {
                    model,
                    task_class,
                    auth,
                    account,
                } = serde_json::from_value(args).map_err(invalid)?;
                let base = self.stored.meta.selection();
                if model.is_none() && task_class.is_none() && auth.is_none() && account.is_none() {
                    return Err(invalid("Specify a model or task class"));
                }
                let selection = self
                    .settings
                    .select(
                        &base,
                        None,
                        model.as_deref(),
                        task_class,
                        auth,
                        account.as_deref(),
                    )
                    .map_err(invalid)?;
                if self.settings.redactor.text(&selection.model) != selection.model {
                    return Err(invalid("Model contains credentials"));
                }
                if let Some(preset) = &self.stored.meta.preset {
                    if preset.plan_only() && selection.route != preset.main.selection.route {
                        // Only an explicit, validated account choice may repair a stale pin.
                        let pinned = &preset.main.selection.route;
                        if account.is_some()
                            && selection.route.is_plan()
                            && preset.targets().all(|t| &t.selection.route == pinned)
                            && !pinned.account.as_deref().is_some_and(|id| {
                                self.settings.auth.as_ref().is_some_and(|a| a.available(id))
                            })
                        {
                            let mut updated = preset.clone();
                            updated.main.selection = selection.clone();
                            updated.main.effort = self.stored.meta.effort;
                            updated.subagents.selection.route = selection.route.clone();
                            for target in updated.routes.values_mut() {
                                target.selection.route = selection.route.clone();
                            }
                            self.settings.validate_preset(&updated).map_err(invalid)?;
                            self.append(None, Event::SessionPreset(Some(updated)))?;
                            return Ok(json!({"selection": selection}));
                        }
                        return Err(invalid("This preset pins the ChatGPT account. Use /preset off before changing billing or account."));
                    }
                    if selection.route.provider == paper_core::route::ProviderId::Local
                        && preset.targets().any(|t| {
                            t.selection.route.provider != paper_core::route::ProviderId::Local
                        })
                    {
                        return Err(invalid("Use /preset off before switching to a local model"));
                    }
                }
                if selection != base {
                    self.append(None, Event::SessionSelection(selection.clone()))?;
                }
                Ok(json!({"selection": selection}))
            }
            "session.rename" => {
                let name = args["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|name| !name.is_empty() && name.len() <= 256)
                    .ok_or_else(|| invalid("Session name must contain 1 to 256 bytes"))?;
                if name != self.stored.meta.name {
                    self.append(
                        None,
                        Event::SessionMetadata {
                            name: name.into(),
                            provider: self.stored.meta.provider.clone(),
                        },
                    )?;
                }
                Ok(json!({"name":self.stored.meta.name}))
            }
            "session.info" => {
                let goal = self.stored.goal();
                let (children, children_running, quota) = {
                    let catalog = self.catalog.lock().expect("catalog");
                    let (children, running) = catalog
                        .spawn_counts(&self.stored.meta.id)
                        .map_err(storage_error)?;
                    let quota = catalog
                        .quota_state(&self.stored.meta.route.quota_account())
                        .map_err(storage_error)?
                        .map(|state| {
                            json!({
                                "used_percent": state.used_percent,
                                "window_minutes": state.window_minutes,
                                "resets_at": state.resets_at,
                                "observed_at": state.observed_at,
                                "exhausted_until": state.exhausted_until,
                            })
                        });
                    (children, running, quota)
                };
                let spawn_budget = self
                    .stored
                    .meta
                    .policy
                    .as_ref()
                    .and_then(|policy| policy.token_budget);
                Ok(json!({
                    "session": self.stored.meta,
                    "goal": goal,
                    "usage": self.stored.usage(),
                    "usage_by_selection": self.stored.usage_by_selection(),
                    "remaining_goal_tokens": goal.and_then(Goal::remaining),
                    "goal_overrun_tokens": goal.map(Goal::overrun),
                    "spawn_budget": spawn_budget,
                    "children": {"total": children, "running": children_running},
                    "quota": quota,
                }))
            }
            "session.goal" => {
                let req: GoalRequest = serde_json::from_value(args).map_err(invalid)?;
                let goal = match req.action {
                    GoalAction::Get => return Ok(json!({"goal":self.stored.goal()})),
                    GoalAction::Set => {
                        let text = req
                            .text
                            .filter(|text| !text.trim().is_empty() && text.len() <= 16 * 1024)
                            .ok_or_else(|| {
                                invalid("Expected nonempty goal text up to 16384 bytes")
                            })?;
                        if req.token_budget == Some(0) {
                            return Err(invalid("Token budget must be positive"));
                        }
                        Goal {
                            version: 1,
                            id: GoalId(format!("goal_{}", uuid::Uuid::new_v4().simple())),
                            text,
                            token_budget: req.token_budget,
                            tokens_used: 0,
                            estimated_tokens: 0,
                            status: GoalStatus::Active,
                        }
                    }
                    GoalAction::Complete | GoalAction::Clear => {
                        let mut goal = self
                            .stored
                            .goal()
                            .cloned()
                            .ok_or_else(|| invalid("No goal"))?;
                        goal.status = match req.action {
                            GoalAction::Complete => GoalStatus::Completed,
                            _ => GoalStatus::Cleared,
                        };
                        goal
                    }
                };
                if self.stored.meta.archived {
                    return Err(invalid("Session is archived"));
                }
                if self.stored.goal().is_some_and(|old| old.id != goal.id) {
                    if let Some(charge) = self.stored.unfinished_charge() {
                        self.append(self.active_id().cloned(), charge)?;
                    }
                }
                self.append(turn, Event::GoalChanged(goal))?;
                self.settings.dispatch.notify_one();
                Ok(json!({"goal":self.stored.goal()}))
            }
            "schedule.wake" => {
                if let Some(schedule) = self.schedule_receipt(start_seq)? {
                    return Ok(json!(schedule));
                }
                let args: Wake = serde_json::from_value(args).map_err(invalid)?;
                let goal = self
                    .stored
                    .goal()
                    .filter(|goal| goal.status == GoalStatus::Active)
                    .ok_or_else(|| invalid("An active goal is required"))?;
                let request = ScheduleRequest {
                    kind: TriggerKind::Once,
                    at: Some(args.at),
                    cron: None,
                    timezone: None,
                    catch_up: true,
                    prompt: args.prompt,
                };
                let mut schedule = request
                    .prepare(self.stored.meta.id.clone(), (self.settings.clock)())
                    .map_err(invalid)?;
                schedule.goal_id = Some(goal.id.clone());
                self.persist_schedule(schedule, start_seq, turn)
            }
            _ => Err(RpcError::new(-32601, "Unknown session operation")),
        }
    }
}
