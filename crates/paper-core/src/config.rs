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
    pub ui: UiConfig,
    pub web: WebConfig,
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
        let model_name = model.strip_prefix("deepseek/").unwrap_or(model);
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
    pub fn load(path: &Path) -> Result<Self> {
        let config: Self = read_config(path)?;
        ensure!(
            config.defaults.provider == "deepseek",
            "Paper supports the deepseek provider"
        );
        config.defaults.context.validate()?;
        ensure!(config.defaults.max_steps > 0, "max_steps must be positive");
        ensure!(
            config.providers.deepseek.idle_timeout_secs > 0,
            "idle_timeout_secs must be positive"
        );
        let key = &config.providers.deepseek.api_key_env;
        ensure!(
            !key.is_empty() && !key.contains(['=', '\0']),
            "invalid api_key_env"
        );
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
