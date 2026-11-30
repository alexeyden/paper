use crate::route::{AuthMode, ProviderId, Route, Selection, TaskClass};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
};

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
    pub pricing: HashMap<String, ModelPrice>,
    pub ui: UiConfig,
    pub web: WebConfig,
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
            max_steps: 50,
            context: ContextLimits::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ContextLimits {
    pub context_window: usize,
    pub compaction_threshold: f64,
    pub model_context_windows: HashMap<String, usize>,
}

impl Default for ContextLimits {
    fn default() -> Self {
        Self {
            context_window: 128_000,
            compaction_threshold: 0.7,
            model_context_windows: HashMap::new(),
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
            .unwrap_or(self.context_window)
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
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Providers {
    pub deepseek: DeepSeekConfig,
    pub openai: OpenAiConfig,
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
            ProviderId::Deepseek => AuthMode::ApiKey,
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
        let default = config.selection()?;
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
        config.task_routes()?;
        config.defaults.context.validate()?;
        ensure!(config.defaults.max_steps > 0, "max_steps must be positive");
        for (key, timeout) in [
            (
                &config.providers.deepseek.api_key_env,
                config.providers.deepseek.idle_timeout_secs,
            ),
            (
                &config.providers.openai.api_key_env,
                config.providers.openai.idle_timeout_secs,
            ),
        ] {
            ensure!(timeout > 0, "idle_timeout_secs must be positive");
            ensure!(
                !key.is_empty() && !key.contains(['=', '\0']),
                "invalid api_key_env"
            );
        }
        Ok(config)
    }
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
