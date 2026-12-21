use anyhow::Result;
use paper_core::config::{Config, Paths};
use paper_core::route::ProviderId;
use paper_daemon::server::Server;
use paper_providers::{DeepSeek, Kimi, OpenAi, Provider};
use std::{collections::HashMap, env, sync::Arc};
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
    let selection = config.selection()?;
    let task_routes = config.task_routes()?;
    let child_route = config.agent_child_selection()?;
    let agents = config.agents.clone();
    let limits = config.limits.clone();
    let key = |name: &str| env::var(name).ok().filter(|key| !key.is_empty());
    let deepseek_key = key(&config.providers.deepseek.api_key_env);
    let openai_key = key(&config.providers.openai.api_key_env);
    let local_key = key(&config.providers.local.api_key_env);
    let kimi_key = key(&config.providers.kimi.api_key_env);
    let mut providers: HashMap<_, Arc<dyn Provider>> = HashMap::new();
    if let Some(key) = &deepseek_key {
        providers.insert(
            ProviderId::Deepseek,
            Arc::new(DeepSeek::new(
                &config.providers.deepseek,
                Some(key.clone()),
            )?),
        );
    }
    if let Some(key) = &openai_key {
        providers.insert(
            ProviderId::Openai,
            Arc::new(OpenAi::new(&config.providers.openai, key.clone())?),
        );
    }
    if let Some(key) = &kimi_key {
        providers.insert(
            ProviderId::Kimi,
            Arc::new(Kimi::new(&config.providers.kimi, Some(key.clone()))?),
        );
    }
    if let Some(key) = &local_key {
        providers.insert(
            ProviderId::Local,
            Arc::new(paper_providers::Local::new(
                &config.providers.local,
                key.clone(),
            )?),
        );
    }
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
    let secrets = deepseek_key
        .into_iter()
        .chain(openai_key)
        .chain(kimi_key)
        .chain(local_key)
        .chain(key("DEEPSEEK_API_KEY"))
        .chain(key("OPENAI_API_KEY"))
        .chain(key("KIMI_API_KEY"))
        .chain(brave_key)
        .collect();
    let server = Server::bind_with_routes(
        &paths.socket,
        paths.state,
        selection,
        providers,
        config.defaults.max_steps,
        secrets,
        config.defaults.context,
    )?
    .with_web_tools(web)
    .with_presets(config.presets)
    .with_task_routes(task_routes)
    .with_agents(agents, child_route)
    .with_limits(limits)
    .with_pricing(config.pricing)
    .with_credentials(
        paths.config.with_file_name("credentials.json"),
        config.providers,
    )?
    .with_project_memory_auto_save(config.project_memory.auto_save)
    .with_config_path(paths.config);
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
