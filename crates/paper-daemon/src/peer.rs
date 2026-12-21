use crate::{
    schedule::invalid,
    session::{storage_error, Session},
};
use paper_core::{
    event::Event,
    ids::{MessageId, SessionId, TurnId},
    peer::PeerMessage,
    rpc::RpcError,
    schedule::{InputSource, PendingInput},
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

fn string<'a>(args: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    args[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid(format!("Expected {key}")))
}
fn operation_key(args: &Value, seq: Option<u64>) -> Result<String, RpcError> {
    if let Some(seq) = seq {
        return Ok(format!("tool_{seq}"));
    }
    let id = string(args, "operation_id")?;
    if id.len() > 128 {
        return Err(invalid("Operation ID exceeds 128 bytes"));
    }
    Ok(format!("rpc_{id}"))
}

fn claim_path(cwd: &str, path: &str) -> Result<PathBuf, RpcError> {
    let mut resolved = PathBuf::new();
    for component in Path::new(cwd).join(path).components() {
        use std::path::Component::*;
        match component {
            ParentDir => {
                resolved.pop();
            }
            CurDir => {}
            other => {
                resolved.push(other.as_os_str());
                match resolved.canonicalize() {
                    Ok(path) => resolved = path,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(invalid(e)),
                }
            }
        }
    }
    Ok(resolved)
}

impl Session {
    pub(super) fn peer_operation(
        &mut self,
        method: &str,
        args: Value,
        seq: Option<u64>,
    ) -> Result<Value, RpcError> {
        let now = (self.settings.clock)();
        let caller = self.stored.meta.id.clone();
        if method == "agent.list" {
            return self
                .catalog
                .lock()
                .expect("catalog")
                .peer_list(&args, now)
                .map_err(invalid);
        }
        let op = if matches!(method, "agent.send" | "agent.wait") {
            let op = format!("{method}/{}", operation_key(&args, seq)?);
            if let Some(receipt) = self
                .catalog
                .lock()
                .expect("catalog")
                .peer_receipt(&caller, &op)
                .map_err(storage_error)?
            {
                return Ok(receipt);
            }
            Some(op)
        } else {
            None
        };
        if method == "agent.spawn" {
            return self.spawn_child(&args, seq);
        }
        if self.stored.meta.archived {
            return Err(invalid("Session is archived"));
        }
        match method {
            "agent.wait" => {
                let op = op.expect("keyed operation");
                let target = self.peer_target(string(&args, "to")?)?;
                let result = self
                    .catalog
                    .lock()
                    .expect("catalog")
                    .subscribe(
                        &caller,
                        &target.id,
                        paper_core::ids::WaitId(format!("wait_{}", uuid::Uuid::new_v4().simple())),
                        &op,
                        now,
                    )
                    .map_err(storage_error)?;
                self.settings.dispatch.notify_one();
                Ok(result)
            }
            "agent.send" => {
                let op = op.expect("keyed operation");
                let target = self.peer_target(string(&args, "to")?)?;
                let summary = string(&args, "summary")?.to_owned();
                let body = string(&args, "body")?.to_owned();
                let paths: Vec<String> =
                    serde_json::from_value(args.get("paths").cloned().unwrap_or(json!([])))
                        .map_err(invalid)?;
                if summary.len() + body.len() + paths.iter().map(String::len).sum::<usize>()
                    > 1_000_000
                    || paths.len() > 100
                {
                    return Err(invalid("Message exceeds size limit"));
                }
                let reply_to = args
                    .get("replyTo")
                    .map(|v| serde_json::from_value(v.clone()))
                    .transpose()
                    .map_err(invalid)?
                    .flatten();
                let msg = PeerMessage {
                    id: MessageId(format!("msg_{}", uuid::Uuid::new_v4().simple())),
                    from: caller,
                    to: target.id,
                    summary,
                    body,
                    completion: None,
                    reply_to,
                    origin: if seq.is_some() { "model" } else { "user" }.into(),
                    at: now,
                };
                for path in &paths {
                    self.path_action(path, None, "reference")?;
                }
                let result = self
                    .catalog
                    .lock()
                    .expect("catalog")
                    .send_peer(&msg, &op, &paths)
                    .map_err(invalid)?;
                self.settings.dispatch.notify_one();
                Ok(result)
            }
            "agent.claim" => {
                let path = string(&args, "path")?;
                let kind = args["kind"].as_str().unwrap_or(
                    if Path::new(&self.stored.meta.cwd).join(path).is_dir() {
                        "directory"
                    } else {
                        "file"
                    },
                );
                if !matches!(kind, "file" | "directory") {
                    return Err(invalid("Invalid claim kind"));
                }
                self.path_action(path, Some(kind), args["mode"].as_str().unwrap_or("write"))
            }
            "agent.release" => Ok(
                json!({"released":self.catalog.lock().expect("catalog").release_claim(&caller,string(&args,"id")?).map_err(invalid)?}),
            ),
            _ => Err(invalid("Unknown peer operation")),
        }
    }

    pub(super) fn peer_target(
        &self,
        query: &str,
    ) -> Result<paper_core::session::SessionMeta, RpcError> {
        let peers = self
            .catalog
            .lock()
            .expect("catalog")
            .lookup(query)
            .map_err(storage_error)?;
        let [peer] = peers.as_slice() else {
            return Err(invalid(if peers.is_empty() {
                "Unknown peer"
            } else {
                "Ambiguous peer name; use the session ID"
            }));
        };
        if peer.id == self.stored.meta.id {
            return Err(invalid("Expected another session"));
        }
        if let Some(policy) = self
            .stored
            .meta
            .policy
            .as_ref()
            .filter(|p| p.parent.is_some())
        {
            let child =
                peer.policy.as_ref().and_then(|p| p.parent.as_ref()) == Some(&self.stored.meta.id);
            let sibling = policy.siblings
                && peer
                    .policy
                    .as_ref()
                    .is_some_and(|p| p.parent == policy.parent);
            if policy.parent.as_ref() != Some(&peer.id) && !sibling && !child {
                return Err(invalid("Child may only contact its family"));
            }
        }
        Ok(peer.clone())
    }

    pub(super) fn path_action(
        &mut self,
        path: &str,
        publish: Option<&str>,
        mode: &str,
    ) -> Result<Value, RpcError> {
        let path = claim_path(&self.stored.meta.cwd, path)?;
        let canonical = path.to_str().ok_or_else(|| invalid("Invalid path"))?;
        if self.settings.redactor.text(canonical) != canonical {
            return Err(invalid("Claim path contains credentials"));
        }
        let now = (self.settings.clock)();
        let owner = &self.stored.meta.id;
        let catalog = self.catalog.lock().expect("catalog");
        let claims = catalog.live_claims(None, now).map_err(storage_error)?;
        let overlaps = claims
            .into_iter()
            .filter(|v| {
                let other = Path::new(&v.path);
                v.owner != *owner
                    && (path == other
                        || v.kind == "directory" && path.starts_with(other)
                        || (publish == Some("directory") || path.is_dir())
                            && other.starts_with(&path))
            })
            .collect::<Vec<_>>();
        let id = if let Some(kind) = publish {
            let seconds = std::env::var("PAPER_CLAIM_TTL_SECONDS")
                .ok()
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(900)
                .clamp(1, 86400);
            Some(
                catalog
                    .claim(
                        &format!("claim_{}", uuid::Uuid::new_v4().simple()),
                        owner,
                        canonical,
                        kind,
                        mode,
                        now,
                        now + chrono::Duration::seconds(seconds),
                    )
                    .map_err(storage_error)?,
            )
        } else {
            None
        };
        drop(catalog);
        for conflict in &overlaps {
            self.append(
                self.active_id().cloned(),
                Event::ClaimWarning {
                    owner: conflict.owner.clone(),
                    path: conflict.path.clone(),
                },
            )?;
        }
        Ok(json!({"id":id,"overlaps":overlaps}))
    }

    pub(super) fn display_message(
        &mut self,
        input: &PendingInput,
        turn: Option<TurnId>,
    ) -> Result<String, RpcError> {
        let InputSource::Message { id, .. } = &input.source else {
            return Ok(input.text.clone());
        };
        let msg = self
            .catalog
            .lock()
            .expect("catalog")
            .message(id)
            .map_err(storage_error)?;
        if msg.to != self.stored.meta.id {
            return Err(storage_error("Invalid message recipient"));
        }
        let budget = self.settings.context.window(&self.stored.meta.model) as usize;
        let excerpt = msg.excerpt((budget / 8).clamp(64, 8192));
        if !self.stored.displayed(id) {
            self.append(turn, Event::PeerReceived(msg))?;
        }
        Ok(excerpt)
    }

    pub(super) fn drain_messages(
        &mut self,
        turn: &TurnId,
        incorporate: bool,
    ) -> Result<Vec<String>, RpcError> {
        let mut texts = Vec::new();
        if self.active_id() != Some(turn)
            || self
                .stored
                .waiting()
                .is_some_and(|(_, w)| w.resolution.is_none())
        {
            return Ok(texts);
        }
        for _ in 0..4 {
            let input = self
                .catalog
                .lock()
                .expect("catalog")
                .queued_head(&self.stored.meta.id)
                .map_err(storage_error)?;
            let Some(input) = input.filter(|p| matches!(p.source, InputSource::Message { .. }))
            else {
                break;
            };
            if input
                .source
                .goal_id()
                .is_some_and(|goal| self.stored.turn_goal() != Some(goal))
            {
                break;
            }
            if input.source.display_only() {
                self.display_message(&input, Some(turn.clone()))?;
                self.catalog
                    .lock()
                    .expect("catalog")
                    .acknowledge_input(&input, None)
                    .map_err(storage_error)?;
                continue;
            }
            let accepted = self.stored.submission(&input.id.0).map_err(storage_error)?;
            if accepted.is_none() {
                let text = self.display_message(&input, Some(turn.clone()))?;
                if !incorporate {
                    break;
                }
                self.append(
                    Some(turn.clone()),
                    Event::PeerIncorporated {
                        submission_id: input.id.0.clone(),
                        text: text.clone(),
                    },
                )?;
                texts.push(text);
            }
            self.catalog
                .lock()
                .expect("catalog")
                .acknowledge_input(&input, Some(accepted.as_ref().unwrap_or(turn)))
                .map_err(storage_error)?;
        }
        Ok(texts)
    }
}

impl Session {
    fn spawn_child(&mut self, args: &Value, seq: Option<u64>) -> Result<Value, RpcError> {
        use paper_core::peer::{ChildPolicy, Spawn};
        let op = operation_key(args, seq)?;
        let existing = self
            .catalog
            .lock()
            .expect("catalog")
            .spawn_receipt(&self.stored.meta.id, &op)
            .map_err(storage_error)?;
        if let Some((spawn, ready)) = existing {
            return self.activate_spawn(spawn, ready);
        }
        if self.stored.meta.archived {
            return Err(invalid("Session is archived"));
        }
        let prompt = string(args, "prompt")?;
        if prompt.len() > 128 * 1024 {
            return Err(invalid("Task prompt exceeds 128 KiB"));
        }
        let meta = &self.stored.meta;
        let cwd = Path::new(&meta.cwd)
            .join(args["cwd"].as_str().unwrap_or("."))
            .canonicalize()
            .map_err(invalid)?;
        if !cwd.is_dir() {
            return Err(invalid("Child cwd must be a directory"));
        }
        let canonical = cwd.to_str().ok_or_else(|| invalid("Invalid cwd"))?;
        if self.settings.redactor.text(canonical) != canonical {
            return Err(invalid("Child cwd contains credentials"));
        }
        let task_class = args
            .get("task_class")
            .cloned()
            .filter(|value| !value.is_null())
            .map(serde_json::from_value::<paper_core::route::TaskClass>)
            .transpose()
            .map_err(invalid)?;
        let model = args["model"].as_str();
        let mut preset = meta.preset.clone();
        let selection = if let Some(preset) = &mut preset {
            let target = preset.child(task_class).clone();
            if model.is_some_and(|model| {
                model != target.selection.model && model != target.selection.slug()
            }) {
                return Err(invalid(
                    "The active preset selects the child model. Choose a task_class instead.",
                ));
            }
            self.settings
                .provider(&target.selection.route)
                .map_err(invalid)?;
            preset.main = target.clone();
            target.selection
        } else {
            let task_class = task_class.unwrap_or(paper_core::route::TaskClass::Bulk);
            // Keep local work on the same endpoint even when a global task route is paid.
            let local = meta.route.provider == paper_core::route::ProviderId::Local;
            let mut selection = self
                .settings
                .select(
                    &meta.selection(),
                    None,
                    model,
                    (!local).then_some(task_class),
                    None,
                    None,
                )
                .map_err(invalid)?;
            if local && selection.route.provider != meta.route.provider {
                return Err(invalid("Local sessions require local subagents"));
            }
            if seq.is_some()
                && model.is_some()
                && selection.route != meta.route
                && !self
                    .settings
                    .task_routes
                    .values()
                    .any(|allowed| allowed == &selection)
            {
                return Err(invalid(
                    "Child model route requires explicit user selection",
                ));
            }
            if selection.route.is_plan() {
                match self.settings.agents.plan_auth_children {
                    paper_core::config::PlanAuthChildren::Inherit => {}
                    paper_core::config::PlanAuthChildren::Deny => {
                        return Err(invalid(
                        "Subagents cannot use ChatGPT plan billing; pass an API-key model or task_class",
                    ));
                    }
                    paper_core::config::PlanAuthChildren::ApiKey => {
                        selection = self.settings.child_route.clone().ok_or_else(|| {
                        invalid(
                            "Subagents cannot use ChatGPT plan billing; configure [agents] child_route with an API-key route",
                        )
                    })?;
                        if let Err(error) = self.settings.provider(&selection.route) {
                            return Err(invalid(format!(
                                "The configured [agents] child_route is unavailable: {error}"
                            )));
                        }
                    }
                }
            }
            selection
        };
        // Only explicit RPC callers can override the configured budget.
        // Old model calls may still supply a budget from their history.
        let token_budget = match args
            .get("token_budget")
            .filter(|value| seq.is_none() && !value.is_null())
        {
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|budget| *budget > 0)
                    .ok_or_else(|| invalid("token_budget must be a positive integer"))?,
            ),
            None => self.settings.agents.default_child_token_budget,
        };
        let grants = meta
            .policy
            .as_ref()
            .map(|p| p.tools.clone())
            .unwrap_or_else(|| {
                paper_tools::definitions()
                    .into_iter()
                    .chain(paper_tools::skill_definitions())
                    .map(|t| t.name.to_owned())
                    .collect()
            });
        let requested: Option<Vec<String>> = args
            .get("tools")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(invalid)?;
        let tools = if let Some(requested) = requested {
            let mut subset = Vec::new();
            for name in requested {
                let canonical = grants
                    .iter()
                    .find(|grant| {
                        **grant == name || paper_providers::deepseek_tool_name(grant) == name
                    })
                    .ok_or_else(|| invalid(format!("Unknown or ungranted tool: {name}")))?;
                if !subset.contains(canonical) {
                    subset.push(canonical.clone());
                }
            }
            subset
        } else {
            grants
        };
        let spawn = Spawn {
            parent_turn: self.active_id().cloned(),
            preset,
            child: SessionId::fresh(),
            cwd: canonical.into(),
            model: selection.model,
            route: selection.route,
            prompt: prompt.into(),
            policy: ChildPolicy {
                parent: Some(meta.id.clone()),
                tools,
                siblings: args["siblings"].as_bool().unwrap_or(false),
                token_budget,
            },
            goal: self.stored.turn_goal().cloned().or_else(|| {
                self.stored
                    .goal()
                    .filter(|g| g.status == paper_core::work::GoalStatus::Active)
                    .map(|g| g.id.clone())
            }),
            at: (self.settings.clock)(),
        };
        let mut catalog = self.catalog.lock().expect("catalog");
        if let Some(reason) = catalog
            .spawn_admission(
                &meta.id,
                spawn.parent_turn.as_ref(),
                self.settings.agents.max_children_per_turn,
                self.settings.agents.max_concurrent_children,
                self.settings.agents.max_depth,
            )
            .map_err(storage_error)?
        {
            return Err(invalid(reason));
        }
        let (spawn, ready) = catalog
            .reserve_spawn(&meta.id, &op, &spawn)
            .map_err(storage_error)?;
        drop(catalog);
        self.activate_spawn(spawn, ready)
    }

    fn activate_spawn(
        &self,
        spawn: paper_core::peer::Spawn,
        ready: bool,
    ) -> Result<Value, RpcError> {
        if !ready {
            if let Err(error) = self
                .owner
                .upgrade()
                .ok_or_else(|| storage_error("Daemon unavailable"))?
                .initialize_child(&spawn)
            {
                self.catalog
                    .lock()
                    .expect("catalog")
                    .fail_spawn(&spawn.child, &error.message)
                    .map_err(storage_error)?;
                return Err(error);
            }
        }
        Ok(json!({"session_id":spawn.child,"task_id":format!("input_task_{}",spawn.child.0)}))
    }
}
