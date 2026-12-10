use crate::{chat::ChatCompletions, CompletionRequest, EventStream, Provider};
use anyhow::Result;
use paper_core::{config::DeepSeekConfig, route::ProviderId};
use tokio_util::sync::CancellationToken;

pub struct DeepSeek(ChatCompletions);

impl DeepSeek {
    pub fn new(config: &DeepSeekConfig, key: Option<String>) -> Result<Self> {
        ChatCompletions::new(
            ProviderId::Deepseek,
            "DeepSeek",
            "DeepSeek stream ended before its final marker",
            &config.base_url,
            config.idle_timeout_secs,
            key,
        )
        .map(Self)
    }
}

#[async_trait::async_trait]
impl Provider for DeepSeek {
    async fn models(&self) -> Result<Vec<String>> {
        self.0.models().await
    }

    async fn balance(&self) -> Result<Vec<crate::AccountBalance>> {
        self.0.balance().await
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream> {
        self.0.stream(request, cancel).await
    }
}
