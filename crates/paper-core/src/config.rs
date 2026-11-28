use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{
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
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Defaults {
    pub model: String,
    pub provider: String,
    pub max_steps: usize,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            model: "deepseek/deepseek-flash".into(),
            provider: "deepseek".into(),
            max_steps: 50,
        }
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

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let config: Self = match fs::read_to_string(path) {
            Ok(contents) => toml::from_str(&contents)
                .map_err(|_| anyhow::anyhow!("invalid Paper config at {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        ensure!(
            config.defaults.provider == "deepseek",
            "M0 supports the deepseek provider"
        );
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
