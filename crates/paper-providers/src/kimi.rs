use crate::{chat::ChatCompletions, CompletionRequest, EventStream, Provider};
use anyhow::Result;
use paper_core::{config::KimiConfig, route::ProviderId};
use tokio_util::sync::CancellationToken;

pub struct Kimi(ChatCompletions);

impl Kimi {
    pub fn new(config: &KimiConfig, key: Option<String>) -> Result<Self> {
        ChatCompletions::new(
            ProviderId::Kimi,
            "Kimi",
            "Kimi stream ended before its final marker",
            &config.base_url,
            config.idle_timeout_secs,
            key,
        )
        .map(Self)
    }
}

#[async_trait::async_trait]
impl Provider for Kimi {
    async fn models(&self) -> Result<Vec<String>> {
        self.0.models().await
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream> {
        self.0.stream(request, cancel).await
    }
}
