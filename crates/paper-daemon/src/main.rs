use anyhow::Result;
use paper_core::config::{Config, Paths};
use paper_daemon::server::Server;
use paper_providers::DeepSeek;
use std::{env, sync::Arc};
use tokio::signal::unix::{signal, SignalKind};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("paperd: {error:#}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let paths = Paths::resolve()?;
    let config = Config::load(&paths.config)?;
    let key = env::var(&config.providers.deepseek.api_key_env)
        .ok()
        .filter(|key| !key.is_empty());
    let provider = Arc::new(DeepSeek::new(&config.providers.deepseek, key.clone())?);
    let secrets = key
        .into_iter()
        .chain(env::var("DEEPSEEK_API_KEY").ok())
        .collect();
    let server = Server::bind_with_context(
        &paths.socket,
        paths.state,
        config.defaults.model,
        provider,
        config.defaults.max_steps,
        secrets,
        config.defaults.context,
    )?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let stop = CancellationToken::new();
    let shutdown = stop.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
        shutdown.cancel();
    });
    server.serve(stop).await
}
