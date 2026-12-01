use crate::redact::Redactor;
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use paper_core::route::ProviderId;
use paper_core::rpc::MAX_AUTH_REDIRECT_BYTES;
use paper_providers::{CompletionRequest, EventStream, OpenAi, Provider};
use reqwest::{Client, RequestBuilder, Url};
use ring::{
    digest,
    rand::{SecureRandom, SystemRandom},
    signature,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{oneshot, Mutex as AsyncMutex},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const ISSUER: &str = "https://auth.openai.com";
const RESOURCE: &str = "https://api.openai.com/v1";
const REGISTER: &str = "dynamic_agent_client";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const CALLBACK: &str = "/auth/callback";
const LOGIN_DEADLINE: Duration = Duration::from_secs(180);

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Store {
    host_id: Option<String>,
    active: Option<String>,
    accounts: BTreeMap<String, Account>,
    keys: HashMap<ProviderId, String>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Account {
    subject: String,
    client_id: String,
    email: Option<String>,
    credentials: Option<Credentials>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Credentials {
    access_token: String,
    refresh_token: String,
    scope: String,
    expires_at: i64,
}

#[derive(Deserialize)]
struct Tokens {
    token_type: String,
    access_token: String,
    refresh_token: String,
    scope: Option<String>,
    expires_in: u64,
    id_token: Option<String>,
}

impl Tokens {
    fn credentials(self, now: i64, previous_scope: Option<&str>) -> Result<Credentials> {
        ensure!(
            self.token_type.eq_ignore_ascii_case("bearer")
                && !self.access_token.is_empty()
                && !self.refresh_token.is_empty()
                && self.expires_in > 0
                && self.expires_in <= 86_400,
            "Invalid ChatGPT credentials"
        );
        let scope = self
            .scope
            .or_else(|| previous_scope.map(str::to_owned))
            .unwrap_or_default();
        ensure!(
            [
                "offline_access",
                "resource.invoke",
                "chatgpt.tokens.use.direct"
            ]
            .iter()
            .all(|required| scope
                .split_ascii_whitespace()
                .any(|granted| granted == *required)),
            "ChatGPT plan permission was not granted"
        );
        Ok(Credentials {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            scope,
            expires_at: now + self.expires_in as i64,
        })
    }
}

#[derive(Default)]
struct State {
    store: Store,
    flow: Option<LoginFlow>,
    activity: BTreeMap<String, CancellationToken>,
}

impl State {
    fn login_for(&mut self, account: &str) -> Option<&mut LoginFlow> {
        self.flow
            .as_mut()
            .filter(|flow| flow.account.as_deref() == Some(account))
    }
}

struct LoginFlow {
    id: String,
    owner: Option<String>,
    account: Option<String>,
    url: String,
    pending: Option<PendingLogin>,
    result: Option<Result<String, String>>,
}

struct PendingLogin {
    cancellation: CancellationToken,
    callback: Arc<Callback>,
    submit: Option<oneshot::Sender<Option<Authorization>>>,
}

struct Callback {
    redirect: String,
    state: String,
    saved_client: Option<String>,
}

struct Authorization {
    code: String,
    client: String,
}

pub(crate) struct Auth {
    file: PathBuf,
    issuer: String,
    clock: crate::schedule::Clock,
    login_deadline: Duration,
    http: Client,
    state: Mutex<State>,
    update: AsyncMutex<()>,
    redactor: Arc<Redactor>,
}

impl Auth {
    pub(crate) fn load(file: PathBuf, redactor: Arc<Redactor>) -> Result<Self> {
        let store: Store = match fs::symlink_metadata(&file) {
            Ok(meta) => {
                ensure!(meta.is_file() && meta.mode() & 0o777 == 0o600 && meta.uid() == unsafe { libc::geteuid() },
                    "Paper credentials must be a regular file owned by the daemon user with mode 0600");
                ensure!(
                    meta.len() <= 2 * 1024 * 1024,
                    "Paper credentials file exceeds size limit"
                );
                serde_json::from_slice(&fs::read(&file)?)
                    .map_err(|_| anyhow::anyhow!("Invalid Paper credentials file"))?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Store::default(),
            Err(error) => return Err(error.into()),
        };
        redactor.register(
            store
                .accounts
                .values()
                .filter_map(|account| account.credentials.as_ref())
                .flat_map(|credentials| {
                    [
                        credentials.access_token.clone(),
                        credentials.refresh_token.clone(),
                    ]
                })
                .chain(store.keys.values().cloned()),
        );
        Ok(Self {
            file,
            issuer: ISSUER.into(),
            clock: Arc::new(chrono::Utc::now),
            login_deadline: LOGIN_DEADLINE,
            http: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()?,
            state: Mutex::new(State {
                store,
                ..State::default()
            }),
            update: AsyncMutex::new(()),
            redactor,
        })
    }

    fn save(&self, store: &Store) -> Result<()> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(
            self.file
                .parent()
                .context("Credentials directory is missing")?,
        )?;
        let bytes = serde_json::to_vec(store)?;
        ensure!(
            bytes.len() <= 2 * 1024 * 1024,
            "Paper credentials file exceeds size limit"
        );
        use std::io::Write as _;
        let directory = self
            .file
            .parent()
            .context("Credentials directory is missing")?;
        let metadata = fs::symlink_metadata(directory)?;
        // SAFETY: geteuid returns this process's effective UID.
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o022 == 0,
            "Paper credentials directory must be writable only by its owner"
        );
        let temporary = directory.join(format!(".credentials-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &self.file)?;
            fs::File::open(directory)?.sync_all()
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        Ok(())
    }

    pub(crate) fn key(&self, provider: ProviderId) -> Option<String> {
        self.state
            .lock()
            .expect("auth")
            .store
            .keys
            .get(&provider)
            .cloned()
    }

    pub(crate) fn set_key(&self, provider: ProviderId, key: Option<String>) -> Result<()> {
        if let Some(key) = &key {
            ensure!(
                (16..=4096).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic()),
                "Invalid API key format"
            );
            self.redactor.register([key.clone()]);
        }
        let mut state = self.state.lock().expect("auth");
        let mut next = state.store.clone();
        if let Some(key) = key {
            next.keys.insert(provider, key);
        } else {
            next.keys.remove(&provider);
        }
        self.save(&next)?;
        state.store = next;
        Ok(())
    }

    pub(crate) fn active(&self) -> Option<String> {
        self.state.lock().expect("auth").store.active.clone()
    }

    pub(crate) fn available(&self, id: &str) -> bool {
        self.state
            .lock()
            .expect("auth")
            .store
            .accounts
            .get(id)
            .is_some_and(|account| account.credentials.is_some())
    }

    pub(crate) fn status(&self) -> Value {
        let state = self.state.lock().expect("auth");
        let accounts: Vec<_> = state.store.accounts.iter().map(|(id, account)|
            json!({"id":id,"email":account.email,"signed_in":account.credentials.is_some()})
        ).collect();
        let flow = state.flow.as_ref();
        let pending = flow.is_some_and(|flow| flow.pending.is_some());
        let result = flow.and_then(|flow| flow.result.as_ref());
        json!({"accounts":accounts,"active_account":state.store.active,"pending":pending,
            "flow_id":flow.map(|flow| &flow.id),
            "authorization_url":flow.filter(|_| pending).map(|flow| &flow.url),
            "account":result.and_then(|result| result.as_ref().ok()),
            "error":result.and_then(|result| result.as_ref().err())})
    }

    pub(crate) async fn begin(
        self: &Arc<Self>,
        account: Option<&str>,
        owner: Option<String>,
    ) -> Result<Value> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let redirect = format!(
            "http://127.0.0.1:{}{CALLBACK}",
            listener.local_addr()?.port()
        );
        let nonce = random()?;
        let csrf = random()?;
        let verifier = random()?;
        let challenge =
            URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes()));
        let mut authorize = Url::parse(&format!("{}/api/accounts/authorize", self.issuer))?;
        let cancel = CancellationToken::new();
        let (submit, pasted) = oneshot::channel();
        let id = uuid::Uuid::new_v4().to_string();
        let (existing, callback) = {
            let mut state = self.state.lock().expect("auth");
            ensure!(
                state
                    .flow
                    .as_ref()
                    .is_none_or(|flow| flow.pending.is_none()),
                "A ChatGPT sign-in is already pending"
            );
            let existing = account
                .map(|id| {
                    let entry = state
                        .store
                        .accounts
                        .get(id)
                        .context("Unknown ChatGPT account")?;
                    Ok::<_, anyhow::Error>((
                        id.to_owned(),
                        entry.client_id.clone(),
                        entry.subject.clone(),
                    ))
                })
                .transpose()?;
            if state.store.host_id.is_none() {
                let mut next = state.store.clone();
                next.host_id = Some(format!("urn:uuid:{}", uuid::Uuid::new_v4()));
                self.save(&next)?;
                state.store = next;
            }
            authorize.query_pairs_mut().extend_pairs([
                (
                    "client_id",
                    existing.as_ref().map_or(REGISTER, |(_, client, _)| client),
                ),
                (
                    "ext_agent_host_id",
                    state.store.host_id.as_deref().expect("host id"),
                ),
                ("response_type", "code"),
                ("redirect_uri", &redirect),
                ("scope", SCOPES),
                ("resource", RESOURCE),
                ("state", &csrf),
                ("nonce", &nonce),
                ("code_challenge_method", "S256"),
                ("code_challenge", &challenge),
            ]);
            if existing.is_none() {
                authorize
                    .query_pairs_mut()
                    .append_pair("agent_name_hint", "Paper");
            }
            let callback = Arc::new(Callback {
                redirect,
                state: csrf,
                saved_client: existing.as_ref().map(|(_, client, _)| client.clone()),
            });
            state.flow = Some(LoginFlow {
                id: id.clone(),
                owner,
                account: account.map(str::to_owned),
                url: authorize.to_string(),
                pending: Some(PendingLogin {
                    cancellation: cancel.clone(),
                    callback: callback.clone(),
                    submit: Some(submit),
                }),
                result: None,
            });
            (existing, callback)
        };

        let this = Arc::clone(self);
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(anyhow::anyhow!("ChatGPT sign-in cancelled")),
                result = timeout(this.login_deadline, async {
                    let authorization = tokio::select! {
                        biased;
                        pasted = pasted => pasted.context("ChatGPT sign-in ended")?,
                        browser = callback.listen(listener) => browser?,
                    };
                    let Authorization { code, client } =
                        authorization.context("ChatGPT sign-in was denied")?;
                    this.redactor.register([code.clone()]);
                    let _update = this.update.lock().await;
                    let tokens = this.tokens(&[
                        ("grant_type", "authorization_code"), ("client_id", &client), ("code", &code),
                        ("code_verifier", &verifier), ("redirect_uri", &callback.redirect), ("resource", RESOURCE),
                    ]).await?;
                    let id_token = tokens.id_token.as_deref().context("ChatGPT sign-in omitted its ID token")?;
                    let (subject, email) = this.identity(id_token, &client, &nonce).await?;
                    if let Some((_, _, expected)) = &existing {
                        ensure!(expected == &subject, "ChatGPT returned a different account");
                    }
                    let credentials = tokens.credentials((this.clock)().timestamp(), None)?;
                    let mut state = this.state.lock().expect("auth");
                    ensure!(!cancel.is_cancelled(), "ChatGPT sign-in cancelled");
                    let id = existing.map_or_else(|| uuid::Uuid::new_v4().to_string(), |(id, _, _)| id);
                    let mut next = state.store.clone();
                    next.accounts.insert(id.clone(), Account { subject, client_id:client, email,
                        credentials: Some(credentials) });
                    next.active = Some(id.clone());
                    this.save(&next)?;
                    state.store = next;
                    let flow = state.flow.as_mut().expect("pending login flow");
                    flow.account = Some(id.clone());
                    flow.pending = None;
                    flow.result = Some(Ok(id));
                    Ok::<_, anyhow::Error>(())
                }) => result.unwrap_or_else(|_| Err(anyhow::anyhow!("ChatGPT sign-in expired"))),
            };
            if let Err(error) = result {
                let mut state = this.state.lock().expect("auth");
                let flow = state.flow.as_mut().expect("pending login flow");
                flow.pending = None;
                flow.result = Some(Err(error.to_string()));
            }
        });
        Ok(json!({"authorization_url":authorize.as_str(),"flow_id":id}))
    }

    pub(crate) fn submit_redirect(&self, flow_id: &str, redirect: &str) -> Result<()> {
        let mut state = self.state.lock().expect("auth");
        let pending = state
            .flow
            .as_mut()
            .filter(|flow| flow.id == flow_id)
            .and_then(|flow| flow.pending.as_mut())
            .filter(|pending| !pending.cancellation.is_cancelled())
            .context("This ChatGPT sign-in is no longer pending")?;
        let fields = pending.callback.fields(redirect.trim())?;
        let authorization = pending.callback.authorization(fields)?;
        pending
            .submit
            .take()
            .context("A ChatGPT redirect was already received")?
            .send(authorization)
            .map_err(|_| anyhow::anyhow!("A ChatGPT redirect was already received"))
    }

    pub(crate) fn cancel(&self, owner: Option<&str>) -> bool {
        let state = self.state.lock().expect("auth");
        let pending = state
            .flow
            .as_ref()
            .filter(|flow| flow.owner.as_deref() == owner)
            .and_then(|flow| flow.pending.as_ref());
        if let Some(pending) = pending {
            pending.cancellation.cancel();
        }
        pending.is_some()
    }

    async fn tokens(&self, form: &[(&str, &str)]) -> Result<Tokens> {
        let tokens: Tokens = document(
            self.http
                .post(format!("{}/api/accounts/oauth/token", self.issuer))
                .form(form),
        )
        .await?;
        self.redactor.register(
            [tokens.access_token.clone(), tokens.refresh_token.clone()]
                .into_iter()
                .chain(tokens.id_token.clone()),
        );
        Ok(tokens)
    }

    async fn identity(
        &self,
        token: &str,
        client: &str,
        nonce: &str,
    ) -> Result<(String, Option<String>)> {
        let keys: Value = document(
            self.http
                .get(format!("{}/.well-known/jwks.json", self.issuer)),
        )
        .await?;
        verify_identity(
            token,
            client,
            nonce,
            &keys,
            &self.issuer,
            (self.clock)().timestamp(),
        )
    }

    async fn access(
        self: &Arc<Self>,
        id: &str,
        rejected: Option<String>,
    ) -> Result<(String, CancellationToken)> {
        let auth = self.clone();
        let id = id.to_owned();
        // Finish persisting a rotating token even if the inference caller is cancelled.
        tokio::spawn(async move { auth.refresh_if_needed(&id, rejected.as_deref()).await })
            .await
            .context("ChatGPT credential task ended")?
    }

    async fn refresh_if_needed(
        &self,
        id: &str,
        rejected: Option<&str>,
    ) -> Result<(String, CancellationToken)> {
        let _update = self.update.lock().await;
        let (account, activity) = {
            let mut state = self.state.lock().expect("auth");
            let account = state
                .store
                .accounts
                .get(id)
                .filter(|account| account.credentials.is_some())
                .context("Sign in to the selected ChatGPT account")?
                .clone();
            let activity = state.activity.entry(id.into()).or_default().clone();
            (account, activity)
        };
        let credentials = account.credentials.as_ref().expect("signed-in account");
        if credentials.expires_at > (self.clock)().timestamp() + 60
            && rejected != Some(credentials.access_token.as_str())
        {
            return Ok((credentials.access_token.clone(), activity));
        }
        let tokens = self
            .tokens(&[
                ("grant_type", "refresh_token"),
                ("client_id", &account.client_id),
                ("refresh_token", &credentials.refresh_token),
                ("resource", RESOURCE),
            ])
            .await;
        if tokens
            .as_ref()
            .is_err_and(|error| error.is::<RevokedGrant>())
        {
            let mut state = self.state.lock().expect("auth");
            let mut next = state.store.clone();
            next.accounts
                .get_mut(id)
                .expect("account held by update lock")
                .credentials = None;
            if next.active.as_deref() == Some(id) {
                next.active = None;
            }
            self.save(&next)?;
            state.store = next;
            if let Some(activity) = state.activity.remove(id) {
                activity.cancel();
            }
        }
        let tokens = tokens?;
        let credentials =
            tokens.credentials((self.clock)().timestamp(), Some(&credentials.scope))?;
        let token = credentials.access_token.clone();
        let mut state = self.state.lock().expect("auth");
        let mut next = state.store.clone();
        next.accounts
            .get_mut(id)
            .expect("account held by update lock")
            .credentials = Some(credentials);
        self.save(&next)?;
        state.store = next;
        Ok((token, activity))
    }

    pub(crate) async fn logout(&self, id: Option<&str>) -> Result<Value> {
        let id = {
            let mut state = self.state.lock().expect("auth");
            let id = id
                .or(state.store.active.as_deref())
                .context("Select a ChatGPT account")?
                .to_owned();
            if let Some(pending) = state.login_for(&id).and_then(|flow| flow.pending.as_ref()) {
                pending.cancellation.cancel();
            }
            id
        };
        let _update = self.update.lock().await;
        let (client, token) = {
            let mut state = self.state.lock().expect("auth");
            let mut next = state.store.clone();
            let account = next
                .accounts
                .get_mut(&id)
                .context("Unknown ChatGPT account")?;
            let credentials = account.credentials.take();
            let client = account.client_id.clone();
            if next.active.as_deref() == Some(&id) {
                next.active = None;
            }
            self.save(&next)?;
            state.store = next;
            // A reauth may have started while logout waited for the update lock.
            if let Some(flow) = state.login_for(&id) {
                if let Some(pending) = &flow.pending {
                    pending.cancellation.cancel();
                } else if flow.result.as_ref().is_some_and(Result::is_ok) {
                    flow.result = Some(Err("ChatGPT account signed out".into()));
                }
            }
            if let Some(activity) = state.activity.remove(&id) {
                activity.cancel();
            }
            (
                client,
                credentials.map(|credentials| credentials.refresh_token),
            )
        };
        let revoked = match token {
            Some(token) => self.revoke(&client, &token).await.is_ok(),
            None => true,
        };
        Ok(json!({"logged_out":true,"remote_revocation_confirmed":revoked}))
    }

    async fn revoke(&self, client: &str, token: &str) -> Result<()> {
        let discovery: Value = document(
            self.http
                .get(format!("{}/.well-known/openid-configuration", self.issuer)),
        )
        .await?;
        let endpoint = Url::parse(
            discovery["revocation_endpoint"]
                .as_str()
                .context("Missing revocation endpoint")?,
        )?;
        ensure!(
            endpoint.origin().ascii_serialization() == self.issuer
                && endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.fragment().is_none(),
            "Invalid revocation endpoint"
        );
        for attempt in 0..3 {
            let response = self
                .http
                .post(endpoint.clone())
                .form(&[
                    ("token", token),
                    ("token_type_hint", "refresh_token"),
                    ("client_id", client),
                ])
                .send()
                .await;
            match response {
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) if !response.status().is_server_error() => break,
                _ if attempt < 2 => tokio::time::sleep(Duration::from_millis(250 << attempt)).await,
                _ => break,
            }
        }
        bail!("ChatGPT revocation could not be confirmed")
    }
}

fn random() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Could not generate sign-in challenge"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Debug)]
struct RevokedGrant;

impl std::fmt::Display for RevokedGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChatGPT authorization expired or was revoked. Sign in again.")
    }
}

impl std::error::Error for RevokedGrant {}

async fn document<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    let mut response = request
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("ChatGPT sign-in service is unavailable"))?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("ChatGPT sign-in response was interrupted"))?
    {
        ensure!(
            bytes.len() + chunk.len() <= 256 * 1024,
            "ChatGPT sign-in response exceeds limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    if status.as_u16() == 400
        && serde_json::from_slice::<Value>(&bytes)
            .is_ok_and(|body| body["error"] == "invalid_grant")
    {
        return Err(RevokedGrant.into());
    }
    ensure!(
        status.is_success(),
        "ChatGPT sign-in returned HTTP {status}"
    );
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid ChatGPT sign-in response"))
}

impl Callback {
    fn fields(&self, redirect: &str) -> Result<HashMap<String, String>> {
        let invalid = || anyhow::anyhow!("Paste the full ChatGPT redirect URL for this sign-in");
        ensure!(
            redirect.len() <= MAX_AUTH_REDIRECT_BYTES
                && redirect.bytes().all(|byte| byte.is_ascii_graphic()),
            invalid()
        );
        let mut url = Url::parse(redirect).map_err(|_| invalid())?;
        ensure!(url.fragment().is_none(), invalid());
        let mut fields = HashMap::new();
        ensure!(
            url.query_pairs().all(|(key, value)| {
                fields
                    .insert(key.into_owned(), value.into_owned())
                    .is_none()
            }),
            invalid()
        );
        url.set_query(None);
        ensure!(
            url.as_str() == self.redirect && fields.get("state") == Some(&self.state),
            invalid()
        );
        Ok(fields)
    }

    fn authorization(&self, mut fields: HashMap<String, String>) -> Result<Option<Authorization>> {
        if fields.contains_key("error") {
            return Ok(None);
        }
        let client = fields
            .remove("client_id")
            .or_else(|| self.saved_client.clone())
            .filter(|client| client.starts_with("oaiapp_") && client.len() <= 256)
            .context("ChatGPT sign-in omitted a valid issued client ID")?;
        ensure!(
            self.saved_client
                .as_ref()
                .is_none_or(|saved| saved == &client),
            "ChatGPT returned a different client ID"
        );
        let code = fields
            .remove("code")
            .filter(|code| !code.is_empty())
            .context("ChatGPT sign-in omitted its authorization code")?;
        Ok(Some(Authorization { code, client }))
    }

    async fn listen(&self, listener: TcpListener) -> Result<Option<Authorization>> {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let Ok(Ok(url)) = timeout(
                Duration::from_secs(2),
                callback_url(&mut socket, &self.redirect),
            )
            .await
            else {
                continue;
            };
            let Ok(fields) = self.fields(&url) else {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            };
            drop(listener);
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n").await;
            return self.authorization(fields);
        }
    }
}

async fn callback_url(socket: &mut TcpStream, redirect: &str) -> Result<String> {
    let mut input = BufReader::new(socket);
    let frame = paper_core::rpc::read_frame(&mut input, &mut Vec::new(), MAX_AUTH_REDIRECT_BYTES)
        .await?
        .context("Missing browser callback")?;
    let line = std::str::from_utf8(&frame)?;
    let mut fields = line.split_ascii_whitespace();
    ensure!(fields.next() == Some("GET"), "Invalid browser callback");
    let path = fields.next().context("Missing browser callback path")?;
    let query = path
        .strip_prefix(CALLBACK)
        .filter(|suffix| suffix.starts_with('?'))
        .context("Invalid browser callback path")?;
    ensure!(
        matches!(fields.next(), Some("HTTP/1.0" | "HTTP/1.1")) && fields.next().is_none(),
        "Invalid browser callback"
    );
    Ok(format!("{redirect}{query}"))
}

fn verify_identity(
    token: &str,
    client: &str,
    nonce: &str,
    keys: &Value,
    issuer: &str,
    now: i64,
) -> Result<(String, Option<String>)> {
    let parts: Vec<_> = token.split('.').collect();
    let [header, claims, sig] = parts.as_slice() else {
        bail!("Malformed ChatGPT ID token")
    };
    let decode = |value| {
        URL_SAFE_NO_PAD
            .decode(value)
            .map_err(|_| anyhow::anyhow!("Malformed ChatGPT ID token"))
    };
    let header_value: Value = serde_json::from_slice(&decode(*header)?)
        .map_err(|_| anyhow::anyhow!("Malformed ChatGPT ID token header"))?;
    let kid = header_value["kid"]
        .as_str()
        .context("ChatGPT ID token omitted its signing key")?;
    ensure!(
        header_value["alg"] == "RS256",
        "Unsupported ChatGPT ID token signing algorithm"
    );
    let mut matches = keys["keys"]
        .as_array()
        .context("Missing ChatGPT signing keys")?
        .iter()
        .filter(|key| {
            key["kid"] == kid
                && key["kty"] == "RSA"
                && (key["alg"].is_null() || key["alg"] == "RS256")
                && (key["use"].is_null() || key["use"] == "sig")
        });
    let key = matches.next().context("Unknown ChatGPT signing key")?;
    ensure!(matches.next().is_none(), "Ambiguous ChatGPT signing key");
    let n = decode(key["n"].as_str().context("Invalid ChatGPT signing key")?)?;
    let e = decode(key["e"].as_str().context("Invalid ChatGPT signing key")?)?;
    signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(
            &signature::RSA_PKCS1_2048_8192_SHA256,
            format!("{header}.{claims}").as_bytes(),
            &decode(*sig)?,
        )
        .map_err(|_| anyhow::anyhow!("Invalid ChatGPT ID token signature"))?;
    let claims: Value = serde_json::from_slice(&decode(*claims)?)
        .map_err(|_| anyhow::anyhow!("Malformed ChatGPT ID token claims"))?;
    let aud = &claims["aud"];
    let audience_valid = aud == client
        || aud.as_array().is_some_and(|values| {
            values.iter().any(|aud| aud == client) && (values.len() == 1 || claims["azp"] == client)
        });
    ensure!(
        claims["iss"] == issuer
            && audience_valid
            && (claims["azp"].is_null() || claims["azp"] == client)
            && claims["nonce"] == nonce
            && claims["exp"].as_i64().is_some_and(|exp| now < exp)
            && claims["iat"].as_i64().is_some_and(|iat| iat <= now + 60)
            && claims["nbf"].as_i64().is_none_or(|nbf| nbf <= now + 60),
        "Invalid ChatGPT ID token claims"
    );
    let subject = claims["sub"]
        .as_str()
        .filter(|sub| !sub.is_empty())
        .context("ChatGPT ID token omitted its subject")?;
    let email = claims["email"]
        .as_str()
        .filter(|email| !email.chars().any(char::is_control))
        .map(str::to_owned);
    Ok((subject.into(), email))
}

pub(crate) struct PlanProvider {
    pub(crate) auth: Arc<Auth>,
    pub(crate) account: String,
    pub(crate) idle_secs: u64,
}

#[async_trait::async_trait]
impl Provider for PlanProvider {
    async fn models(&self) -> Result<Vec<String>> {
        let (token, activity) = self.auth.access(&self.account, None).await?;
        let adapter = OpenAi::plan(token, self.idle_secs)?;
        tokio::select! {
            biased;
            _ = activity.cancelled() => bail!("ChatGPT account signed out"),
            models = adapter.models() => models,
        }
    }

    async fn stream(
        &self,
        request: CompletionRequest,
        cancel: CancellationToken,
    ) -> Result<EventStream> {
        use futures_util::StreamExt;
        let (token, activity) = self.auth.access(&self.account, None).await?;
        let adapter = OpenAi::plan(token, self.idle_secs)?;
        let auth = self.auth.clone();
        let account = self.account.clone();
        let refresh = Box::new(
            move |rejected| -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<String>> + Send>,
            > {
                Box::pin(async move { Ok(auth.access(&account, Some(rejected)).await?.0) })
            },
        );
        let mut stream = tokio::select! {
            biased;
            _ = activity.cancelled() => bail!("ChatGPT account signed out"),
            stream = adapter.stream_with_refresh(request, cancel, Some(refresh)) => stream?,
        };
        Ok(Box::pin(async_stream::try_stream! {
            loop {
                let item = tokio::select! {
                    biased;
                    _ = activity.cancelled() => Err(anyhow::anyhow!("ChatGPT account signed out")),
                    item = stream.next() => match item {
                        Some(item) => item,
                        None => return,
                    },
                };
                yield item?;
            }
        }))
    }
}

#[cfg(test)]
mod tests;
