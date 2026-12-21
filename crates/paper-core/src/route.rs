use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderId {
    #[default]
    Deepseek,
    Openai,
    Kimi,
    Local,
}

impl ProviderId {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "deepseek" => Ok(Self::Deepseek),
            "openai" => Ok(Self::Openai),
            "kimi" => Ok(Self::Kimi),
            "local" => Ok(Self::Local),
            _ => anyhow::bail!("Unsupported provider"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Deepseek => "deepseek",
            Self::Openai => "openai",
            Self::Kimi => "kimi",
            Self::Local => "local",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    #[default]
    ApiKey,
    ChatgptPlan,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    #[default]
    Default,
    Low,
    Medium,
    High,
    Max,
}

impl Effort {
    pub fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "default" => Self::Default,
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "max" => Self::Max,
            _ => anyhow::bail!("Unsupported reasoning effort"),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    pub fn explicit(self) -> Option<Self> {
        (self != Self::Default).then_some(self)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Route {
    pub provider: ProviderId,
    pub auth: AuthMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl Route {
    /// The accounting key for this route. Plan usage is per ChatGPT account;
    /// API-key usage is per provider.
    pub fn quota_account(&self) -> String {
        match self.auth {
            AuthMode::ChatgptPlan => self
                .account
                .clone()
                .unwrap_or_else(|| "chatgpt_plan".into()),
            AuthMode::ApiKey => format!("api-key:{}", self.provider.name()),
        }
    }

    pub fn is_plan(&self) -> bool {
        self.auth == AuthMode::ChatgptPlan
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialOrd, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskClass {
    Bulk,
    Reasoning,
    PlanningReview,
    LowCost,
    LongContext,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    #[serde(flatten)]
    pub route: Route,
    pub model: String,
}

impl AuthMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::ApiKey => "API key",
            Self::ChatgptPlan => "ChatGPT plan",
        }
    }
}

impl Selection {
    pub fn resolve(base: &Self, provider: Option<&str>, model: Option<&str>) -> Result<Self> {
        let model_provider = model
            .and_then(|model| model.split_once('/'))
            .map(|(prefix, _)| ProviderId::parse(prefix))
            .transpose()?;
        let provider = provider.map(ProviderId::parse).transpose()?;
        ensure!(
            provider.zip(model_provider).is_none_or(|(a, b)| a == b),
            "Model and provider conflict"
        );
        let selected = provider.or(model_provider).unwrap_or(base.route.provider);
        let route = if selected == base.route.provider {
            base.route.clone()
        } else {
            Route {
                provider: selected,
                ..Route::default()
            }
        };
        let model = model
            .or_else(|| (selected == base.route.provider).then_some(base.model.as_str()))
            .or_else(|| (selected == ProviderId::Deepseek).then_some("deepseek-flash"))
            .or_else(|| (selected == ProviderId::Kimi).then_some("k3.1-pro"))
            .context("Specify a model for the selected provider")?;
        let slug = model.split_once('/').map_or(model, |(_, slug)| slug);
        ensure!(
            !slug.is_empty()
                && slug.len() <= 240
                && (selected == ProviderId::Local || !slug.contains('/'))
                && slug.split('/').all(|part| {
                    !matches!(part, "" | "." | "..")
                        && part.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':')
                        })
                }),
            "Invalid model name"
        );
        Ok(Self {
            route,
            model: format!("{}/{}", selected.name(), slug),
        })
    }

    pub fn slug(&self) -> &str {
        self.model
            .split_once('/')
            .map_or(&self.model, |(_, slug)| slug)
    }
}
