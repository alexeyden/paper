//! Configuration is resolved once, when a user applies a preset. Persist the
//! resolved routes so config edits cannot silently change billing on resume.
use crate::route::{AuthMode, Effort, ProviderId, Route, Selection, TaskClass};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetConfig {
    pub model: String,
    #[serde(default)]
    pub auth: AuthMode,
    #[serde(default)]
    pub effort: Effort,
    pub subagents: String,
    #[serde(default)]
    pub subagent_effort: Effort,
    #[serde(default)]
    pub routes: BTreeMap<TaskClass, ChildRoute>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ChildRoute {
    Model(String),
    Detailed {
        model: Option<String>,
        effort: Option<Effort>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub selection: Selection,
    pub effort: Effort,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    pub main: Target,
    pub subagents: Target,
    pub routes: BTreeMap<TaskClass, Target>,
}

impl PresetConfig {
    pub fn resolve(&self, name: &str, account: Option<String>) -> Result<Preset> {
        ensure!(!name.is_empty() && name.len() <= 48 && name != "off"
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c,b'-'|b'_')),
            "Use a short preset name with letters, digits, hyphens or underscores (off is reserved)");
        ensure!(
            self.model.contains('/'),
            "Preset model requires a provider prefix"
        );
        let mut selection = Selection::resolve(
            &Selection {
                route: Route::default(),
                model: String::new(),
            },
            None,
            Some(&self.model),
        )?;
        selection.route.auth = self.auth;
        if self.auth == AuthMode::ChatgptPlan {
            ensure!(
                selection.route.provider == ProviderId::Openai,
                "ChatGPT plan requires OpenAI"
            );
            selection.route.account = account;
        }
        let target = |model: &str, effort| -> Result<Target> {
            let child = if model == "inherit" {
                selection.clone()
            } else {
                ensure!(
                    model.contains('/'),
                    "Child models require a provider prefix or inherit"
                );
                Selection::resolve(&selection, None, Some(model))?
            };
            ensure!(
                selection.route.provider != ProviderId::Local
                    || child.route.provider == ProviderId::Local,
                "Local sessions require local subagents"
            );
            Ok(Target {
                selection: child,
                effort,
            })
        };
        let subagents = target(&self.subagents, self.subagent_effort)?;
        let mut routes = BTreeMap::new();
        for (&class, route) in &self.routes {
            let child = match route {
                ChildRoute::Model(model) => target(model, self.subagent_effort)?,
                ChildRoute::Detailed { model, effort } => {
                    ensure!(model.is_some() || effort.is_some(), "Empty preset route");
                    target(
                        model.as_deref().unwrap_or(&self.subagents),
                        effort.unwrap_or(self.subagent_effort),
                    )?
                }
            };
            routes.insert(class, child);
        }
        Ok(Preset {
            name: name.into(),
            main: Target {
                selection,
                effort: self.effort,
            },
            subagents,
            routes,
        })
    }
}

impl Preset {
    pub fn child(&self, class: Option<TaskClass>) -> &Target {
        class
            .and_then(|c| self.routes.get(&c))
            .unwrap_or(&self.subagents)
    }

    pub fn targets(&self) -> impl Iterator<Item = &Target> {
        [&self.main, &self.subagents]
            .into_iter()
            .chain(self.routes.values())
    }

    pub fn plan_only(&self) -> bool {
        self.targets().all(|t| t.selection.route.is_plan())
    }

    pub fn guidance(&self) -> String {
        let describe = |t: &Target| format!("{} ({})", t.selection.model, t.effort.name());
        let mut text = format!(
            "Choose a task class. Default: {}",
            describe(&self.subagents)
        );
        for (class, target) in &self.routes {
            text.push_str(&format!(
                ", {}: {}",
                serde_json::json!(class),
                describe(target)
            ));
        }
        text
    }
}
