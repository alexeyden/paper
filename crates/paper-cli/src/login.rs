use crate::{
    client::{Client, RemoteError},
    commands::login_params,
    input::Key,
    terminal::Terminal,
    AuthMode, Selection,
};
use anyhow::{ensure, Context, Result};
use paper_core::{
    route::{AuthMode as Billing, ProviderId, Route, Selection as Model},
    rpc::MAX_AUTH_REDIRECT_BYTES,
};
use paper_ui::layout;
use serde_json::{json, Value};
use std::{future::Future, time::Duration};
use tokio::{
    task::JoinHandle,
    time::{timeout, Instant},
};

const OPTIONS: [&str; 5] = [
    "Continue with ChatGPT",
    "OpenAI API key",
    "DeepSeek API key",
    "Kimi API key",
    "Local API key",
];
const KEY_PROVIDERS: [ProviderId; 4] = [
    ProviderId::Openai,
    ProviderId::Deepseek,
    ProviderId::Kimi,
    ProviderId::Local,
];
const POLL: Duration = Duration::from_millis(500);

pub struct Login {
    page: Page,
    job: Option<JoinHandle<Result<Update>>>,
    model_picker: bool,
}

enum Page {
    Picker(usize),
    Key(ProviderId, String),
    Busy(&'static str),
    Browser(Browser),
    Account(String),
    Models(Vec<Model>, usize, bool),
    Error(String),
}

pub(crate) struct Browser {
    id: String,
    url: String,
    owner: Option<String>,
    next: Instant,
    disconnected_at: Option<Instant>,
    step: BrowserStep,
}

enum BrowserStep {
    Waiting,
    Paste {
        value: String,
        message: Option<&'static str>,
    },
    Submitting,
}

pub(crate) enum RedirectSubmission {
    Accepted,
    Rejected,
    Unsupported,
}

pub(crate) enum Update {
    Browser(Browser),
    RedirectSubmitted(RedirectSubmission),
    Status(Value),
    Account(String),
    SignedIn(Route),
    Models(Vec<Model>),
    Cancelled,
}

pub enum Action {
    None,
    Close,
    Create(Model),
}

impl Login {
    pub fn new() -> Self {
        Self {
            page: Page::Picker(0),
            job: None,
            model_picker: false,
        }
    }

    pub fn model_picker(requested: Option<String>) -> Self {
        let mut login = Self {
            page: Page::Busy("Finding models for the saved ChatGPT account…"),
            model_picker: true,
            job: None,
        };
        login.run(async move {
            let status = rpc("auth.status", json!({})).await?;
            let chatgpt = &status["chatgpt"];
            let account = requested
                .as_deref()
                .or_else(|| chatgpt["active_account"].as_str());
            let account = account
                .filter(|id| {
                    chatgpt["accounts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|entry| entry["id"] == *id && entry["signed_in"] == true)
                })
                .context("No saved ChatGPT sign-in for this account. Use /login to sign in.")?;
            catalog(Some(plan(account.into()))).await
        });
        login
    }

    pub fn available_models() -> Self {
        let mut login = Self {
            page: Page::Busy("Finding available models…"),
            model_picker: true,
            job: None,
        };
        login.run(catalog(None));
        login
    }

    fn run(&mut self, work: impl Future<Output = Result<Update>> + Send + 'static) {
        self.job = Some(tokio::spawn(work));
    }

    // A status poll is independent of the session stream and can reconnect to the daemon.
    pub fn poll(&mut self) {
        if matches!(&self.page, Page::Browser(flow)
            if matches!(flow.step, BrowserStep::Waiting) && flow.next <= Instant::now())
            && self.job.is_none()
        {
            self.run(async { Ok(Update::Status(rpc("auth.status", json!({})).await?)) });
        }
    }

    pub async fn completed(&mut self) -> Result<Option<Update>> {
        let Some(job) = &mut self.job else {
            return std::future::pending().await;
        };
        let result = job.await;
        self.job = None;
        result?.map(Some)
    }

    pub fn apply(
        &mut self,
        result: Result<Option<Update>>,
        creation: Option<&Selection>,
    ) -> Option<String> {
        let result = match result {
            Ok(Some(Update::Status(status))) => {
                let Page::Browser(flow) = &mut self.page else {
                    return None;
                };
                let status = &status["chatgpt"];
                if status["flow_id"].as_str() != Some(flow.id.as_str()) {
                    Err(anyhow::anyhow!(
                        "The daemon no longer has this browser sign-in."
                    ))
                } else if status["pending"] == true {
                    flow.next = Instant::now() + POLL;
                    flow.disconnected_at = None;
                    return None;
                } else if let Some(account) = status["account"].as_str() {
                    Ok(Update::SignedIn(plan(account.to_owned())))
                } else {
                    Err(anyhow::anyhow!(
                        "{}",
                        status["error"]
                            .as_str()
                            .unwrap_or("ChatGPT sign-in did not complete.")
                    ))
                }
            }
            Ok(Some(update)) => Ok(update),
            Ok(None) => return None,
            Err(error) => {
                if let Page::Browser(flow) = &mut self.page {
                    let now = Instant::now();
                    let disconnected = flow.disconnected_at.get_or_insert(now);
                    if now.duration_since(*disconnected) < Duration::from_secs(30) {
                        flow.next = now + POLL;
                        return None;
                    }
                }
                Err(error)
            }
        };
        match result {
            Ok(Update::Browser(flow)) => self.page = Page::Browser(flow),
            Ok(Update::RedirectSubmitted(submission)) => {
                if let Page::Browser(flow) = &mut self.page {
                    match submission {
                        RedirectSubmission::Accepted => {
                            flow.step = BrowserStep::Waiting;
                            flow.next = Instant::now();
                        }
                        RedirectSubmission::Rejected => {
                            flow.step = BrowserStep::Paste {
                                value: String::new(),
                                message: Some("Couldn't submit the redirect URL. Copy the full URL from your browser and try again."),
                            };
                        }
                        RedirectSubmission::Unsupported => {
                            self.page = Page::Error(
                                "This paperd version cannot accept pasted redirect URLs.\nInstall the matching paperd version and restart the daemon.\nThen go back and start a fresh sign-in.".into(),
                            );
                        }
                    }
                }
            }
            Ok(Update::Account(account)) => self.page = Page::Account(account),
            Ok(Update::SignedIn(route)) if creation.is_some() => {
                self.page = Page::Busy("Finding models for this sign-in…");
                self.run(catalog(Some(route)));
            }
            Ok(Update::SignedIn(_)) => {
                return Some("Signed in. Use /model to select a model and billing mode.".into());
            }
            Ok(Update::Models(models)) => {
                let requested = creation.expect("startup model request");
                let preferred = models
                    .iter()
                    .position(|model| matches_request(model, requested));
                let selected = preferred.unwrap_or(0);
                self.page = Page::Models(models, selected, preferred.is_none());
            }
            Ok(Update::Cancelled) => self.page = Page::Picker(0),
            Ok(Update::Status(_)) => unreachable!(),
            Err(error) => self.page = Page::Error(error.to_string()),
        }
        None
    }

    fn browser(&mut self, requested: Option<String>, force: bool) {
        self.page = Page::Busy("Preparing browser sign-in…");
        self.run(async move {
            let status = rpc("auth.status", json!({})).await?;
            let chatgpt = &status["chatgpt"];
            if chatgpt["pending"] == true {
                return Ok(Update::Browser(browser(chatgpt, None)?));
            }
            let active = requested
                .as_deref()
                .or_else(|| chatgpt["active_account"].as_str());
            if !force {
                if let Some(account) = active.filter(|id| {
                    chatgpt["accounts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|entry| entry["id"] == *id && entry["signed_in"] == true)
                }) {
                    return Ok(Update::Account(account.to_owned()));
                }
            }
            let owner = uuid::Uuid::new_v4().to_string();
            let mut args =
                login_params("openai", AuthMode::ChatgptPlan, requested.as_deref(), None);
            args["owner"] = json!(owner);
            match rpc("auth.login", args).await {
                Ok(value) => Ok(Update::Browser(browser(&value, Some(owner))?)),
                Err(error) => {
                    // A concurrent sheet may have started sign-in, or the reply may
                    // have been lost. Observe the flow without claiming cancellation.
                    let status = rpc("auth.status", json!({})).await?;
                    if status["chatgpt"]["pending"] == true {
                        Ok(Update::Browser(browser(&status["chatgpt"], None)?))
                    } else {
                        Err(error)
                    }
                }
            }
        });
    }

    pub fn key(
        &mut self,
        key: Key,
        terminal: &mut Terminal,
        requested: Option<&Selection>,
    ) -> Result<Action> {
        match (&mut self.page, key) {
            (Page::Picker(index), Key::Up) => *index = index.saturating_sub(1),
            (Page::Picker(index), Key::Down) => *index = (*index + 1).min(OPTIONS.len() - 1),
            (Page::Picker(0), Key::Enter) => {
                self.browser(requested.and_then(|s| s.account.clone()), false);
            }
            (Page::Picker(index), Key::Enter) => {
                self.page = Page::Key(KEY_PROVIDERS[*index - 1], String::new());
            }
            (Page::Key(_, key), Key::Text(text) | Key::Paste(text)) => {
                let text = text.trim();
                if key.len() + text.len() <= 4096
                    && text.bytes().all(|byte| byte.is_ascii_graphic())
                {
                    key.push_str(text);
                }
            }
            (Page::Key(_, key), Key::Backspace) => {
                key.pop();
            }
            (Page::Key(provider, key), Key::Enter) if !key.is_empty() => {
                let provider = *provider;
                let args = login_params(
                    provider.name(),
                    AuthMode::ApiKey,
                    None,
                    Some(std::mem::take(key)),
                );
                self.page = Page::Busy("Saving API key…");
                self.run(async move {
                    rpc("auth.login", args).await?;
                    Ok(Update::SignedIn(Route {
                        provider,
                        ..Route::default()
                    }))
                });
            }
            (Page::Account(account), Key::Enter) => {
                let route = plan(account.clone());
                self.page = Page::Busy("Checking sign-in…");
                self.run(async move { Ok(Update::SignedIn(route)) });
            }
            (Page::Account(_), Key::Text(text)) if text == "r" => {
                self.browser(requested.and_then(|s| s.account.clone()), true);
            }
            (Page::Browser(flow), key) => match (&mut flow.step, key) {
                (BrowserStep::Waiting, Key::Enter) => terminal.copy(&flow.url)?,
                (BrowserStep::Waiting, Key::Text(text)) if text == "p" => {
                    if let Some(job) = self.job.take() {
                        job.abort();
                    }
                    flow.step = BrowserStep::Paste {
                        value: String::new(),
                        message: None,
                    };
                }
                (BrowserStep::Paste { value, message }, Key::Paste(text) | Key::Text(text)) => {
                    let text = text.trim();
                    if value.len() + text.len() <= MAX_AUTH_REDIRECT_BYTES
                        && text.bytes().all(|byte| byte.is_ascii_graphic())
                    {
                        value.push_str(text);
                        *message = None;
                    } else {
                        value.clear();
                        *message = Some("Paste a single, complete redirect URL.");
                    }
                }
                (BrowserStep::Paste { value, .. }, Key::Backspace) => {
                    value.pop();
                }
                (BrowserStep::Paste { value, .. }, Key::Enter) if !value.is_empty() => {
                    let redirect = std::mem::take(value);
                    let id = flow.id.clone();
                    flow.step = BrowserStep::Submitting;
                    self.run(async move {
                        let result = rpc(
                            "auth.redirect",
                            json!({"flow_id":id,"redirect_url":redirect}),
                        )
                        .await;
                        let submission = match result {
                            Ok(_) => RedirectSubmission::Accepted,
                            Err(error)
                                if error
                                    .downcast_ref::<RemoteError>()
                                    .is_some_and(|error| error.0.code == -32601) =>
                            {
                                RedirectSubmission::Unsupported
                            }
                            Err(_) => RedirectSubmission::Rejected,
                        };
                        Ok(Update::RedirectSubmitted(submission))
                    });
                }
                (BrowserStep::Paste { .. }, Key::Escape | Key::Ctrl('c')) => {
                    flow.step = BrowserStep::Waiting;
                    flow.next = Instant::now();
                }
                (_, Key::Escape | Key::Ctrl('c')) => {
                    let owner = flow.owner.clone();
                    if let Some(job) = self.job.take() {
                        job.abort();
                    }
                    let Some(owner) = owner else {
                        return Ok(Action::Close);
                    };
                    self.page = Page::Busy("Cancelling browser sign-in…");
                    self.run(async move {
                        rpc(
                            "auth.cancel",
                            json!({"provider":"openai","mode":"chatgpt_plan","owner":owner}),
                        )
                        .await?;
                        Ok(Update::Cancelled)
                    });
                }
                _ => {}
            },
            (Page::Models(_, index, _), Key::Up) => *index = index.saturating_sub(1),
            (Page::Models(models, index, _), Key::Down) => {
                *index = (*index + 1).min(models.len() - 1)
            }
            (Page::Models(models, index, _), Key::Enter) => {
                return Ok(Action::Create(models[*index].clone()));
            }
            (Page::Models(..) | Page::Error(_) | Page::Busy(_), Key::Escape | Key::Ctrl('c'))
                if self.model_picker =>
            {
                return Ok(Action::Close)
            }
            (
                Page::Key(..) | Page::Error(_) | Page::Models(..) | Page::Account(_),
                Key::Escape | Key::Ctrl('c'),
            ) => {
                self.page = Page::Picker(0);
            }
            (Page::Picker(_), Key::Escape | Key::Ctrl('c')) => return Ok(Action::Close),
            _ => {}
        }
        Ok(Action::None)
    }

    pub fn dialog(&self, width: usize, rows: u16) -> (&str, Vec<String>, &str) {
        let wrap = |text: &str| layout::hard_wrap(text, width);
        match &self.page {
            Page::Picker(index) => (
                "Provider sign-in",
                OPTIONS
                    .iter()
                    .enumerate()
                    .map(|(i, name)| format!("{} {name}", if i == *index { "›" } else { " " }))
                    .collect(),
                "↑/↓ Choose · Enter Continue · Esc Close",
            ),
            Page::Key(provider, key) => (
                match provider {
                    ProviderId::Openai => "OpenAI API key",
                    ProviderId::Deepseek => "DeepSeek API key",
                    ProviderId::Kimi => "Kimi API key",
                    ProviderId::Local => "Local API key",
                },
                vec![
                    "Paste or type your API key.".into(),
                    "•".repeat(key.len().min(width)),
                ],
                "Enter Save · Esc Cancel",
            ),
            Page::Busy(message) => ("Provider sign-in", wrap(message), ""),
            Page::Browser(flow) => {
                match &flow.step {
                    BrowserStep::Waiting => {}
                    BrowserStep::Paste { value, message } => {
                        let mut lines = wrap(message.unwrap_or(
                            "Paste the full redirect URL from your browser's address bar.",
                        ));
                        if !value.is_empty() {
                            lines.push("Redirect URL entered.".into());
                        }
                        return ("Paste redirect URL", lines, "Enter Submit · Esc Back");
                    }
                    BrowserStep::Submitting => {
                        return (
                            "Continue with ChatGPT",
                            wrap("Submitting redirect URL…"),
                            "",
                        );
                    }
                }
                let mut lines = vec![if flow.disconnected_at.is_some() {
                    "Waiting to reconnect to paperd…"
                } else {
                    "Waiting for browser sign-in…"
                }
                .into()];
                lines.extend(wrap(&flow.url));
                (
                    "Continue with ChatGPT",
                    lines,
                    if flow.owner.is_some() {
                        "Enter Copy URL · p Paste redirect URL · Esc Cancel"
                    } else {
                        "Enter Copy URL · p Paste redirect URL · Esc Close"
                    },
                )
            }
            Page::Account(account) => {
                let lines = wrap(&format!("Signed in to ChatGPT account {account}."));
                (
                    "Continue with ChatGPT",
                    lines,
                    "Enter Use account · r New sign-in · Esc Back",
                )
            }
            Page::Models(models, index, conflict) => {
                let mut lines = if *conflict {
                    wrap("The requested route is unavailable. Choose a different model or go back to sign-in.")
                } else {
                    Vec::new()
                };
                let model = &models[*index];
                lines.extend(wrap(&format!(
                    "{} · {}",
                    model.model,
                    model.route.auth.label()
                )));
                let room = usize::from(rows.saturating_sub(3)).saturating_sub(lines.len());
                let first = index
                    .saturating_sub(room.saturating_sub(1) / 2)
                    .min(models.len().saturating_sub(room));
                lines.extend(
                    models
                        .iter()
                        .enumerate()
                        .skip(first)
                        .take(room)
                        .map(|(i, model)| {
                            format!("{} {}", if i == *index { "›" } else { " " }, model.model)
                        }),
                );
                (
                    "Choose the first session model",
                    lines,
                    "↑/↓ Choose · Enter Create session · Esc Back",
                )
            }
            Page::Error(error) => ("Sign-in needs attention", wrap(error), "Esc Back"),
        }
    }
}

async fn catalog(route: Option<Route>) -> Result<Update> {
    let response = rpc("model.list", json!({"route":route})).await?;
    let models: Vec<Model> = serde_json::from_value(response["models"].clone())?;
    ensure!(
        !models.is_empty(),
        "{}",
        response["errors"][0]
            .as_str()
            .unwrap_or("No models are available. Use /login to sign in.")
    );
    Ok(Update::Models(models))
}

fn matches_request(model: &Model, request: &Selection) -> bool {
    request
        .provider
        .as_deref()
        .is_none_or(|p| p == model.route.provider.name())
        && request
            .model
            .as_deref()
            .is_none_or(|name| name == model.model || name == model.slug())
        && request.auth.is_none_or(|mode| {
            matches!(
                (mode, model.route.auth),
                (AuthMode::ApiKey, Billing::ApiKey) | (AuthMode::ChatgptPlan, Billing::ChatgptPlan)
            )
        })
        && request
            .account
            .as_ref()
            .is_none_or(|id| model.route.account.as_ref() == Some(id))
}

fn plan(account: String) -> Route {
    Route {
        provider: ProviderId::Openai,
        auth: Billing::ChatgptPlan,
        account: Some(account),
    }
}

fn browser(value: &Value, owner: Option<String>) -> Result<Browser> {
    Ok(Browser {
        id: value["flow_id"]
            .as_str()
            .context("Missing sign-in identifier")?
            .into(),
        url: value["authorization_url"]
            .as_str()
            .context("Missing sign-in URL")?
            .into(),
        owner,
        next: Instant::now(),
        disconnected_at: None,
        step: BrowserStep::Waiting,
    })
}

async fn rpc(method: &str, params: Value) -> Result<Value> {
    timeout(Duration::from_secs(15), async {
        Client::handshake().await?.call(method, params).await
    })
    .await
    .context("Timed out waiting for paperd")?
}

impl Drop for Login {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.abort();
        }
    }
}
