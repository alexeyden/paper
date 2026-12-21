use crate::route::{AuthMode, ProviderId, Route, Selection, TaskClass};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env, fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};
use toml_edit::{DocumentMut, Item, TableLike};

pub struct Paths {
    pub config: PathBuf,
    pub state: PathBuf,
    pub socket: PathBuf,
}

impl Paths {
    pub fn resolve() -> Result<Self> {
        fn absolute(var: &str) -> Option<PathBuf> {
            env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        }
        fn root(var: &str, fallback: &str) -> Result<PathBuf> {
            absolute(var)
                .or_else(|| absolute("HOME").map(|p| p.join(fallback)))
                .with_context(|| format!("set {var} or HOME to an absolute path"))
        }
        let config = root("XDG_CONFIG_HOME", ".config")?.join("paper/config.toml");
        let state = root("XDG_STATE_HOME", ".local/state")?.join("paper");
        let runtime =
            absolute("XDG_RUNTIME_DIR").map_or_else(|| state.clone(), |p| p.join("paper"));
        Ok(Self {
            config,
            state,
            socket: runtime.join("paperd.sock"),
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub defaults: Defaults,
    pub providers: Providers,
    pub routes: HashMap<TaskClass, String>,
    pub presets: std::collections::BTreeMap<String, crate::preset::PresetConfig>,
    pub pricing: HashMap<String, ModelPrice>,
    pub ui: UiConfig,
    pub web: WebConfig,
    pub project_memory: ProjectMemoryConfig,
    pub agents: AgentsConfig,
    pub limits: LimitsConfig,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PlanAuthChildren {
    Inherit,
    #[default]
    ApiKey,
    Deny,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct AgentsConfig {
    #[serde(alias = "max_children")]
    pub max_children_per_turn: usize,
    pub max_concurrent_children: usize,
    pub max_depth: usize,
    pub plan_auth_children: PlanAuthChildren,
    pub child_route: Option<String>,
    pub default_child_token_budget: Option<u64>,
    pub max_concurrent_plan_turns: usize,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            max_children_per_turn: 16,
            max_concurrent_children: 8,
            max_depth: 1,
            plan_auth_children: PlanAuthChildren::ApiKey,
            child_route: Some("deepseek/deepseek-flash".into()),
            default_child_token_budget: Some(1_000_000),
            max_concurrent_plan_turns: 3,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct LimitsConfig {
    pub plan_weekly_fresh_tokens: Option<u64>,
    pub exhaustion_cooldown_secs: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            plan_weekly_fresh_tokens: None,
            exhaustion_cooldown_secs: 3600,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct ProjectMemoryConfig {
    pub auto_save: bool,
}

impl Default for ProjectMemoryConfig {
    fn default() -> Self {
        Self { auto_save: true }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    pub as_of: chrono::NaiveDate,
    pub input_usd_per_million: f64,
    pub cached_input_usd_per_million: f64,
    pub output_usd_per_million: f64,
}

impl ModelPrice {
    pub fn estimate(&self, usage: &crate::event::Usage) -> crate::event::CostEstimate {
        let cached = usage
            .cached_input_tokens
            .unwrap_or(0)
            .min(usage.prompt_tokens);
        let uncached = usage.prompt_tokens - cached;
        crate::event::CostEstimate {
            usd: (uncached as f64 * self.input_usd_per_million
                + cached as f64 * self.cached_input_usd_per_million
                + usage.completion_tokens as f64 * self.output_usd_per_million)
                / 1_000_000.0,
            rates_as_of: self.as_of,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Defaults {
    pub model: String,
    pub provider: String,
    pub max_steps: usize,
    #[serde(flatten)]
    pub context: ContextLimits,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            model: "deepseek/deepseek-flash".into(),
            provider: "deepseek".into(),
            // Zero means no round limit.
            max_steps: 0,
            context: ContextLimits::default(),
        }
    }
}

const KIMI_PRO_CONTEXT_WINDOW: usize = 1_048_576;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ContextLimits {
    pub context_window: usize,
    pub compaction_threshold: f64,
    pub model_context_windows: HashMap<String, usize>,
    pub idle_compaction: bool,
    pub idle_compaction_min_tokens: usize,
    pub idle_compaction_delay_secs: u32,
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self {
            context_window: 128_000,
            compaction_threshold: 0.7,
            model_context_windows: HashMap::new(),
            idle_compaction: true,
            idle_compaction_min_tokens: 200_000,
            idle_compaction_delay_secs: 3600,
        }
    }
}

impl ContextLimits {
    pub fn window(&self, model: &str) -> usize {
        let model_name = model.split_once('/').map_or(model, |(_, slug)| slug);
        self.model_context_windows
            .get(model)
            .or_else(|| self.model_context_windows.get(model_name))
            .copied()
            .unwrap_or_else(|| {
                if model_name == "k3.1-pro" {
                    KIMI_PRO_CONTEXT_WINDOW
                } else {
                    self.context_window
                }
            })
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.context_window > 0 && self.model_context_windows.values().all(|limit| *limit > 0),
            "Context windows must be positive"
        );
        ensure!(
            self.compaction_threshold > 0.0 && self.compaction_threshold < 1.0,
            "compaction_threshold must be between zero and one"
        );
        ensure!(
            self.idle_compaction_min_tokens > 0,
            "idle_compaction_min_tokens must be positive"
        );
        Ok(())
    }
}

#[cfg(test)]
mod context_limit_tests {
    use super::*;

    #[test]
    fn kimi_pro_defaults_to_one_million_and_accepts_overrides() {
        let mut limits = ContextLimits::default();
        assert_eq!(limits.window("kimi/k3.1-pro"), 1_048_576);
        assert_eq!(limits.window("k3.1-pro"), 1_048_576);
        assert_eq!(limits.window("deepseek/deepseek-flash"), 128_000);

        limits
            .model_context_windows
            .insert("kimi/k3.1-pro".into(), 262_144);
        assert_eq!(limits.window("kimi/k3.1-pro"), 262_144);
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Providers {
    pub deepseek: DeepSeekConfig,
    pub openai: OpenAiConfig,
    pub kimi: KimiConfig,
    pub local: LocalConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LocalConfig {
    pub base_url: String,
    pub api_key_env: String,
    pub idle_timeout_secs: u64,
    /// Optional allowlist mapping Paper names to exact server model IDs.
    pub models: HashMap<String, String>,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8888/v1".into(),
            api_key_env: "LOCAL_API_KEY".into(),
            idle_timeout_secs: 300,
            models: HashMap::new(),
        }
    }
}

impl LocalConfig {
    pub fn model_id<'a>(&'a self, slug: &'a str) -> Result<&'a str> {
        if self.models.is_empty() {
            return Ok(slug);
        }
        self.models
            .get(slug)
            .map(String::as_str)
            .context("Unknown local model. Check [providers.local.models]")
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct DeepSeekConfig {
    pub base_url: String,
    pub api_key_env: String,
    pub idle_timeout_secs: u64,
}

impl Default for DeepSeekConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.deepseek.com".into(),
            api_key_env: "DEEPSEEK_API_KEY".into(),
            idle_timeout_secs: 120,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct KimiConfig {
    pub base_url: String,
    pub api_key_env: String,
    pub idle_timeout_secs: u64,
}

impl Default for KimiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.kimi.ai/coding/v1".into(),
            api_key_env: "KIMI_API_KEY".into(),
            idle_timeout_secs: 120,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct OpenAiConfig {
    pub base_url: String,
    pub api_key_env: String,
    pub idle_timeout_secs: u64,
    pub auth: AuthMode,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".into(),
            api_key_env: "OPENAI_API_KEY".into(),
            idle_timeout_secs: 120,
            auth: AuthMode::ApiKey,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Light,
    Dark,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub theme: Theme,
    pub content_width: u16,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: Theme::Light,
            content_width: 100,
        }
    }
}

impl UiConfig {
    pub fn load(path: &Path) -> Result<Self> {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct UiSection {
            ui: UiConfig,
        }
        let section: UiSection = read_config(path)?;
        ensure!(
            section.ui.content_width > 0,
            "content_width must be positive"
        );
        Ok(section.ui)
    }
}

fn read_config<T: Default + serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    match fs::read_to_string(path) {
        Ok(contents) => toml::from_str(&contents)
            .map_err(|_| anyhow::anyhow!("invalid Paper config at {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

impl Config {
    pub fn selection(&self) -> Result<Selection> {
        let provider = ProviderId::parse(&self.defaults.provider)?;
        let auth = match provider {
            ProviderId::Deepseek | ProviderId::Kimi | ProviderId::Local => AuthMode::ApiKey,
            ProviderId::Openai => self.providers.openai.auth,
        };
        let base = Selection {
            route: Route {
                provider,
                auth,
                account: None,
            },
            model: self.defaults.model.clone(),
        };
        Selection::resolve(&base, Some(provider.name()), Some(&base.model))
    }

    pub fn agent_child_selection(&self) -> Result<Option<Selection>> {
        let Some(route) = self.agents.child_route.as_deref() else {
            return Ok(None);
        };
        let mut selection = Selection::resolve(&self.selection()?, None, Some(route))?;
        if selection.route.provider == ProviderId::Openai {
            selection.route.auth = self.providers.openai.auth;
        }
        ensure!(
            selection.route.auth == AuthMode::ApiKey,
            "[agents] child_route must use API-key billing"
        );
        Ok(Some(selection))
    }

    pub fn task_routes(&self) -> Result<HashMap<TaskClass, Selection>> {
        let base = self.selection()?;
        self.routes
            .iter()
            .map(|(&class, model)| {
                let mut selection = Selection::resolve(&base, None, Some(model))?;
                if selection.route.provider == ProviderId::Openai {
                    selection.route.auth = self.providers.openai.auth;
                }
                Ok((class, selection))
            })
            .collect()
    }

    pub fn load(path: &Path) -> Result<Self> {
        let config: Self = read_config(path)?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        let config = self;
        ensure!(
            config.ui.content_width > 0,
            "content_width must be positive"
        );
        let default = config.selection()?;
        for (alias, id) in &config.providers.local.models {
            Selection::resolve(&default, None, Some(&format!("local/{alias}")))?;
            ensure!(
                !id.trim().is_empty() && !id.chars().any(char::is_control),
                "Invalid local model ID"
            );
        }
        for (model, price) in &config.pricing {
            ensure!(
                Selection::resolve(&default, None, Some(model))?.model == *model,
                "Pricing requires a canonical model ID"
            );
            ensure!(
                [
                    price.input_usd_per_million,
                    price.cached_input_usd_per_million,
                    price.output_usd_per_million
                ]
                .into_iter()
                .all(|rate| rate.is_finite() && (0.0..=1_000_000.0).contains(&rate)),
                "Invalid token pricing"
            );
        }
        for (name, preset) in &config.presets {
            preset
                .resolve(name, None)
                .with_context(|| format!("Invalid preset {name}"))?;
        }
        config.task_routes()?;
        config.agent_child_selection()?;
        config.defaults.context.validate()?;
        ensure!(
            config.agents.max_children_per_turn > 0
                && config.agents.max_concurrent_children > 0
                && config.agents.max_depth > 0
                && config.agents.max_concurrent_plan_turns > 0,
            "Agent limits must be positive"
        );
        ensure!(
            config.agents.default_child_token_budget != Some(0),
            "default_child_token_budget must be positive"
        );
        ensure!(
            config.limits.plan_weekly_fresh_tokens != Some(0),
            "plan_weekly_fresh_tokens must be positive"
        );
        for (key, timeout) in [
            (
                &config.providers.local.api_key_env,
                config.providers.local.idle_timeout_secs,
            ),
            (
                &config.providers.deepseek.api_key_env,
                config.providers.deepseek.idle_timeout_secs,
            ),
            (
                &config.providers.openai.api_key_env,
                config.providers.openai.idle_timeout_secs,
            ),
            (
                &config.providers.kimi.api_key_env,
                config.providers.kimi.idle_timeout_secs,
            ),
        ] {
            ensure!(timeout > 0, "idle_timeout_secs must be positive");
            ensure!(
                !key.is_empty() && !key.contains(['=', '\0']),
                "invalid api_key_env"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum ConfigKey {
    Model,
    MaxSteps,
    ContextWindow,
    CompactionThreshold,
    IdleCompaction,
    IdleCompactionMinTokens,
    IdleCompactionDelaySecs,
    OpenAiBilling,
    Theme,
    ContentWidth,
}

impl ConfigKey {
    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "defaults.model" => Self::Model,
            "defaults.max_steps" => Self::MaxSteps,
            "defaults.context_window" => Self::ContextWindow,
            "defaults.compaction_threshold" => Self::CompactionThreshold,
            "defaults.idle_compaction" => Self::IdleCompaction,
            "defaults.idle_compaction_min_tokens" => Self::IdleCompactionMinTokens,
            "defaults.idle_compaction_delay_secs" => Self::IdleCompactionDelaySecs,
            "providers.openai.auth" => Self::OpenAiBilling,
            "ui.theme" => Self::Theme,
            "ui.content_width" => Self::ContentWidth,
            _ => bail!("Unknown or read-only config key"),
        })
    }

    pub fn value(self, config: &Config) -> Value {
        match self {
            Self::Model => json!(config.defaults.model),
            Self::MaxSteps => json!(config.defaults.max_steps),
            Self::ContextWindow => json!(config.defaults.context.context_window),
            Self::CompactionThreshold => json!(config.defaults.context.compaction_threshold),
            Self::IdleCompaction => json!(config.defaults.context.idle_compaction),
            Self::IdleCompactionMinTokens => {
                json!(config.defaults.context.idle_compaction_min_tokens)
            }
            Self::IdleCompactionDelaySecs => {
                json!(config.defaults.context.idle_compaction_delay_secs)
            }
            Self::OpenAiBilling => json!(config.providers.openai.auth),
            Self::Theme => json!(match config.ui.theme {
                Theme::Light => "light",
                Theme::Dark => "dark",
            }),
            Self::ContentWidth => json!(config.ui.content_width),
        }
    }

    pub fn takes_effect(self) -> &'static str {
        match self {
            Self::Theme | Self::ContentWidth => "new_sheet",
            _ => "daemon_restart",
        }
    }

    pub fn write(self, path: &Path, raw: &Value) -> Result<Value> {
        let mut document = match fs::read_to_string(path) {
            Ok(source) => source
                .parse::<DocumentMut>()
                .map_err(|_| anyhow::anyhow!("invalid Paper config at {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => DocumentMut::new(),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let integer = || raw.as_i64().context("Expected a positive integer");
        let non_negative = || {
            raw.as_i64()
                .filter(|value| *value >= 0)
                .context("Expected a non-negative integer")
        };
        let string = || raw.as_str().context("Expected a string");
        match self {
            Self::Model => {
                let model = string()?;
                let (provider, _) = model
                    .split_once('/')
                    .context("Use a canonical provider/model ID")?;
                let table = section(document.as_table_mut(), "defaults")?;
                table.insert("provider", toml_edit::value(provider));
                table.insert("model", toml_edit::value(model));
            }
            Self::MaxSteps => {
                section(document.as_table_mut(), "defaults")?
                    .insert("max_steps", toml_edit::value(non_negative()?));
            }
            Self::ContextWindow => {
                section(document.as_table_mut(), "defaults")?
                    .insert("context_window", toml_edit::value(integer()?));
            }
            Self::CompactionThreshold => {
                section(document.as_table_mut(), "defaults")?.insert(
                    "compaction_threshold",
                    toml_edit::value(raw.as_f64().context("Expected a number")?),
                );
            }
            Self::IdleCompaction => {
                section(document.as_table_mut(), "defaults")?.insert(
                    "idle_compaction",
                    toml_edit::value(raw.as_bool().context("Expected a boolean")?),
                );
            }
            Self::IdleCompactionMinTokens => {
                section(document.as_table_mut(), "defaults")?
                    .insert("idle_compaction_min_tokens", toml_edit::value(integer()?));
            }
            Self::IdleCompactionDelaySecs => {
                section(document.as_table_mut(), "defaults")?.insert(
                    "idle_compaction_delay_secs",
                    toml_edit::value(non_negative()?),
                );
            }
            Self::OpenAiBilling => {
                let providers = section(document.as_table_mut(), "providers")?;
                section(providers, "openai")?.insert("auth", toml_edit::value(string()?));
            }
            Self::Theme => {
                section(document.as_table_mut(), "ui")?
                    .insert("theme", toml_edit::value(string()?));
            }
            Self::ContentWidth => {
                section(document.as_table_mut(), "ui")?
                    .insert("content_width", toml_edit::value(integer()?));
            }
        }
        let source = document.to_string();
        let config: Config =
            toml::from_str(&source).map_err(|_| anyhow::anyhow!("Invalid config value"))?;
        config.validate()?;
        let directory = path.parent().context("Config has no parent directory")?;
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(directory)?;
        let permissions = match fs::symlink_metadata(path) {
            Ok(meta) => {
                ensure!(meta.is_file(), "Config must be a regular file");
                meta.permissions()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::Permissions::from_mode(0o600)
            }
            Err(error) => return Err(error.into()),
        };
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(source.as_bytes())?;
        file.as_file().set_permissions(permissions)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        fs::File::open(directory)?.sync_all()?;
        Ok(self.value(&config))
    }
}

fn section<'a>(parent: &'a mut dyn TableLike, name: &str) -> Result<&'a mut dyn TableLike> {
    if !parent.contains_key(name) {
        parent.insert(name, Item::Table(toml_edit::Table::new()));
    }
    parent
        .get_mut(name)
        .and_then(Item::as_table_like_mut)
        .with_context(|| format!("Invalid config section {name}"))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    pub search: Option<SearchBackend>,
    pub brave: BraveConfig,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchBackend {
    Brave,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct BraveConfig {
    pub endpoint: String,
    pub api_key_env: String,
}

impl Default for BraveConfig {
    fn default() -> Self {
        Self {
            endpoint: "https://api.search.brave.com/res/v1/web/search".into(),
            api_key_env: "BRAVE_SEARCH_API_KEY".into(),
        }
    }
}
