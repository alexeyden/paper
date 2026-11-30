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
    let brave_key = config.web.search.as_ref().and_then(|_| {
        env::var(&config.web.brave.api_key_env)
            .ok()
            .filter(|key| !key.is_empty())
    });
    let brave = match config.web.search {
        Some(paper_core::config::SearchBackend::Brave) => {
            let endpoint = reqwest::Url::parse(&config.web.brave.endpoint)?;
            anyhow::ensure!(
                endpoint.username().is_empty()
                    && endpoint.password().is_none()
                    && (endpoint.scheme() == "https"
                        || (endpoint.scheme() == "http"
                            && matches!(
                                endpoint.host_str(),
                                Some("127.0.0.1" | "localhost" | "[::1]")
                            ))),
                "Brave endpoint must use HTTPS or loopback HTTP"
            );
            Some((endpoint, brave_key.clone()))
        }
        None => None,
    };
    let web = paper_tools::WebTools::new(brave)?;
    let secrets = key
        .into_iter()
        .chain(env::var("DEEPSEEK_API_KEY").ok())
        .chain(brave_key)
        .collect();
    let server = Server::bind_with_context(
        &paths.socket,
        paths.state,
        config.defaults.model,
        provider,
        config.defaults.max_steps,
        secrets,
        config.defaults.context,
    )?
    .with_web_tools(web);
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
