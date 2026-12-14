use crate::{chat::ChatCompletions, CompletionRequest, EventStream, Provider};
use anyhow::Result;
use paper_core::{config::LocalConfig, route::ProviderId};
use tokio_util::sync::CancellationToken;

pub struct Local {
    chat: ChatCompletions,
    config: LocalConfig,
}

impl Local {
    pub fn new(config: &LocalConfig, key: String) -> Result<Self> {
        let chat = ChatCompletions::new(
            ProviderId::Local,
            "Local",
            "Local stream ended before its final marker",
            &config.base_url,
            config.idle_timeout_secs,
            Some(key),
        )?;
        Ok(Self {
            chat,
            config: config.clone(),
        })
    }
}

#[async_trait::async_trait]
impl Provider for Local {
    async fn models(&self) -> Result<Vec<String>> {
        let ids = self.chat.models().await?;
        if self.config.models.is_empty() {
            return Ok(ids);
        }
        Ok(self
            .config
            .models
            .iter()
            .filter(|(_, id)| ids.contains(id))
            .map(|(alias, _)| alias.clone())
            .collect())
    }

    async fn stream(
        &self,
        mut request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream> {
        let slug = request
            .model
            .strip_prefix("local/")
            .unwrap_or(&request.model);
        request.model = format!("local/{}", self.config.model_id(slug)?);
        self.chat.stream(request, cancel).await
    }
}
