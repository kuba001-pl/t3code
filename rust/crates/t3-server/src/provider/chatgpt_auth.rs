//! ChatGPT sign-in of a managed Codex (`apps/server/src/provider/CodexChatGptAuth.ts`): an OAuth
//! client registered per account, its rotating tokens in the secret store, and the profile two
//! servers can hand each other.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use url::Url;
use url::form_urlencoded::Serializer as Form;

use super::auth_flow::{FlowCtx, SetupError};
use super::chatgpt_lock::with_lock;
use super::chatgpt_token::{self, Refused};
use super::lock;
use super::status_acp::sha256_hex;
use crate::config::ServerConfig;
use crate::secrets::SecretStore;
use crate::time::now_ms;

const RESOURCE: &str = "https://api.openai.com/v1";
const REQUIRED_SCOPE: &str = "chatgpt.tokens.use.direct";
const DISCOVERY: &str = "https://auth.openai.com/.well-known/openid-configuration";
const ISSUER: &str = "https://auth.openai.com";
const KEYS_TTL_MS: i64 = 10 * 60_000;
const KEYS_TIMEOUT: Duration = Duration::from_secs(5);
/// Renew well ahead of Codex's cache window plus helper timeout and clock skew.
const RENEWAL_MARGIN_MS: f64 = 3.0 * 60_000.0;
const RENEWAL_TIMEOUT: Duration = Duration::from_secs(20);
const REVOKE_TIMEOUT: Duration = Duration::from_secs(10);
const CHANGE_ACCOUNT: &str = "chatgpt-change-account";
const PROFILE: &str = "chatgpt-profile:";
const UNREACHABLE: &str = "Could not reach ChatGPT sign-in. Try again.";
const UNAVAILABLE: &str = "ChatGPT sign-in is temporarily unavailable. Try again.";
const NOT_RENEWED: &str = "Could not renew the ChatGPT connection. Retry, or sign in again.";

/// A number as JavaScript writes it.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.fract() == 0.0 && value.abs() < 9e15 {
        serializer.serialize_i64(*value as i64)
    } else {
        serializer.serialize_f64(*value)
    }
}

fn number_or_null<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => number(value, serializer),
        None => serializer.serialize_none(),
    }
}

/// A saved sign-in (`Record`).
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Credentials {
    pub client_id: String,
    pub access_token: String,
    refresh_token: Option<String>,
    #[serde(serialize_with = "number")]
    expires_at: f64,
    #[serde(serialize_with = "number_or_null")]
    earliest_refresh_at: Option<f64>,
    scopes: Vec<String>,
    subject: String,
    email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    issuer: Option<String>,
}

impl Credentials {
    pub fn shares_tokens(&self) -> bool {
        self.scopes.iter().any(|scope| scope == REQUIRED_SCOPE)
    }

    pub fn email(&self) -> Option<&str> {
        let email = self.email.as_deref().map(str::trim);
        email.filter(|email| !email.is_empty())
    }

    /// `profileKey`: identity tokens survive a renewal but change with a sign-in, so this binds a
    /// running Codex to the profile it was started with.
    pub fn profile_key(&self) -> String {
        sha256_hex(&json!([self.client_id, self.subject, self.id_token]).to_string())
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sessions {
    active_client_id: Option<String>,
    sessions: Vec<Credentials>,
}

impl Sessions {
    fn active(&self) -> Option<&Credentials> {
        let active = self.active_client_id.as_ref()?;
        self.of(active)
    }

    fn of(&self, client_id: &str) -> Option<&Credentials> {
        self.sessions
            .iter()
            .find(|session| session.client_id == client_id)
    }
}

/// An account's OAuth client (`Registration`). The outer `Option` of the email tells one that is
/// unknown from an account without one.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registration {
    client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connection_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sharing_enabled: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    email: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    redirect_uri: Option<String>,
}

fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

impl Registration {
    fn is_valid(&self) -> bool {
        self.client_id.starts_with("oaiapp_")
            && self.redirect_uri.as_deref().is_none_or(is_callback)
    }

    fn email(&self) -> Option<&str> {
        self.email
            .as_ref()?
            .as_deref()
            .filter(|email| !email.is_empty())
    }
}

/// `http://127.0.0.1:<port>/auth/callback`, or the `localhost` of older registrations.
fn is_callback(uri: &str) -> bool {
    let port = ["http://127.0.0.1:", "http://localhost:"]
        .iter()
        .find_map(|host| uri.strip_prefix(host)?.strip_suffix("/auth/callback"));
    port.is_some_and(|port| {
        (1..=5).contains(&port.len())
            && !port.starts_with('0')
            && port.bytes().all(|byte| byte.is_ascii_digit())
    })
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Registrations {
    profiles: Vec<Registration>,
    last_client_id: Option<String>,
}

impl Registrations {
    fn of(&self, client_id: &str) -> Option<&Registration> {
        self.profiles
            .iter()
            .find(|profile| profile.client_id == client_id)
    }
}

#[derive(Clone, Deserialize)]
struct Endpoints {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    revocation_endpoint: Option<String>,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    token_type: String,
    expires_in: i64,
    scope: String,
    #[serde(default)]
    earliest_refresh_at: Option<Value>,
}

impl Tokens {
    fn of(raw: Value) -> Option<Self> {
        let tokens: Self = serde_json::from_value(raw).ok()?;
        let valid = !tokens.access_token.is_empty()
            && tokens.refresh_token.as_deref() != Some("")
            && tokens.expires_in > 0
            && tokens
                .earliest_refresh_at
                .as_ref()
                .is_none_or(|at| at.is_number() || at.is_string());
        valid.then_some(tokens)
    }

    fn scopes(&self) -> Vec<String> {
        self.scope.split_whitespace().map(str::to_owned).collect()
    }

    fn earliest(&self) -> Option<f64> {
        match self.earliest_refresh_at.as_ref()? {
            Value::String(at) => crate::time::parse_iso(at).map(|at| at as f64),
            at => at.as_f64().map(|at| at * 1000.0),
        }
    }

    fn is_bearer(&self) -> bool {
        self.token_type.eq_ignore_ascii_case("bearer")
    }
}

enum ExchangeError {
    /// Worth another try with the same grant.
    Transient(&'static str),
    Setup(SetupError),
}

impl From<ExchangeError> for SetupError {
    fn from(error: ExchangeError) -> Self {
        match error {
            ExchangeError::Transient(detail) => Self::new("exchange", detail),
            ExchangeError::Setup(error) => error,
        }
    }
}

fn is_transient(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429) || status.is_server_error()
}

/// Where one instance's connection is kept: the server's secret store, or this process only for
/// a sign-in made for another server.
enum Store {
    Disk { secrets: SecretStore, dir: PathBuf },
    Memory(Mutex<HashMap<String, Vec<u8>>>),
}

impl Store {
    fn get(&self, key: &str) -> std::io::Result<Option<Vec<u8>>> {
        match self {
            Self::Disk { secrets, .. } => secrets.get(key),
            Self::Memory(saved) => Ok(lock(saved).get(key).cloned()),
        }
    }

    fn set(&self, key: &str, value: Vec<u8>) -> std::io::Result<()> {
        match self {
            Self::Disk { secrets, .. } => secrets.set(key, &value),
            Self::Memory(saved) => {
                lock(saved).insert(key.to_owned(), value);
                Ok(())
            }
        }
    }

    fn remove(&self, key: &str) -> std::io::Result<()> {
        match self {
            Self::Disk { secrets, .. } => secrets.remove(key),
            Self::Memory(saved) => {
                lock(saved).remove(key);
                Ok(())
            }
        }
    }

    fn lock_file(&self, key: &str) -> Option<PathBuf> {
        match self {
            Self::Disk { dir, .. } => Some(dir.join(format!("{key}.bin"))),
            Self::Memory(_) => None,
        }
    }
}

/// Whether an instance's sign-in may be used now (`withAccess`).
#[derive(Clone, Copy, Default)]
struct Admission {
    changing: bool,
    /// Moves when the sign-in's users have to stop.
    stops: u64,
}

/// What everything using one saved connection in this process shares.
pub(crate) struct Shared {
    /// One sign-in, renewal or removal at a time.
    changing: tokio::sync::Mutex<()>,
    admission: watch::Sender<Admission>,
}

/// Why a task could not use the sign-in to its end.
pub(crate) enum NoAccess {
    Refused(SetupError),
    /// The sign-in changed meanwhile.
    Stopped,
}

impl NoAccess {
    pub fn detail(self) -> String {
        match self {
            Self::Refused(error) => error.detail,
            Self::Stopped => {
                "Provider sign-in is changing. Try again after it finishes.".to_owned()
            }
        }
    }
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            changing: tokio::sync::Mutex::default(),
            admission: watch::Sender::default(),
        })
    }

    pub fn set_changing(&self, changing: bool) {
        self.admission.send_modify(|now| now.changing = changing);
    }

    /// `stopOwnedSessions`.
    pub fn stop_users(&self) {
        self.admission.send_modify(|now| now.stops += 1);
    }

    /// `withAccess`.
    pub async fn with_access<T>(&self, task: impl Future<Output = T>) -> Result<T, NoAccess> {
        let mut admission = self.admission.subscribe();
        let now = *admission.borrow_and_update();
        if now.changing {
            return Err(NoAccess::Refused(SetupError::new(
                "session",
                "Provider sign-in is changing. Try again after it finishes.",
            )));
        }
        tokio::select! {
            done = task => Ok(done),
            _ = admission.wait_for(|next| next.stops != now.stops) => Err(NoAccess::Stopped),
        }
    }
}

/// The shared state of every connection in the secret store, by its key.
static SHARED: LazyLock<Mutex<HashMap<PathBuf, Arc<Shared>>>> = LazyLock::new(Mutex::default);

/// `ProviderCredentialStore.make`: the tuple is hashed so no binding can escape its file name.
fn binding_key(driver: &str, instance_id: &str) -> String {
    let hash = sha256_hex(&format!("{}:{driver}{instance_id}", driver.len()));
    format!("provider-auth-{hash}")
}

pub(super) fn http() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        builder.build().unwrap_or_default()
    });
    &CLIENT
}

fn random_token(size: usize) -> Result<String, SetupError> {
    let mut bytes = vec![0; size];
    getrandom::fill(&mut bytes)
        .map_err(|_| SetupError::new("start", "Could not start sign-in. Try again."))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Default)]
struct Cached {
    endpoints: Option<Endpoints>,
    keys: Option<(Vec<Value>, i64)>,
}

pub(crate) struct ChatGptAuth {
    store: Store,
    pub(super) key: String,
    registration_key: String,
    pub(super) shared: Arc<Shared>,
    environment_id: String,
    default_return_url: Option<String>,
    /// The profile a sign-in for another server reuses.
    reconnects: Option<Value>,
    cached: Mutex<Cached>,
}

impl ChatGptAuth {
    /// The connection of an instance of this server.
    pub fn of_instance(
        config: &ServerConfig,
        instance_id: &str,
        default_return_url: Option<String>,
    ) -> std::io::Result<Arc<Self>> {
        let environment_id = crate::environment::load_or_create_environment_id(&config.state_dir)?;
        let dir = config.secrets_dir();
        let key = binding_key("codex-chatgpt", instance_id);
        let shared = lock(&SHARED)
            .entry(dir.join(&key))
            .or_insert_with(Shared::new)
            .clone();
        Ok(Arc::new(Self {
            store: Store::Disk {
                secrets: SecretStore::new(dir.clone()),
                dir,
            },
            key,
            registration_key: binding_key("codex-chatgpt-registration", instance_id),
            shared,
            environment_id,
            default_return_url,
            reconnects: None,
            cached: Mutex::default(),
        }))
    }

    /// `subscribeChatGptHandoff`: a sign-in for another server, kept in memory only.
    pub fn for_handoff(input: &Value) -> Result<Arc<Self>, SetupError> {
        let text = |key: &str| input[key].as_str().unwrap_or_default().to_owned();
        let instance_id = text("instanceId");
        let auth = Self {
            store: Store::Memory(Mutex::default()),
            key: binding_key("codex-chatgpt", &instance_id),
            registration_key: binding_key("codex-chatgpt-registration", &instance_id),
            shared: Shared::new(),
            environment_id: text("environmentId"),
            default_return_url: Some(text("returnUrl")),
            reconnects: Some(input["profile"].clone()).filter(|profile| !profile.is_null()),
            cached: Mutex::default(),
        };
        if let Some(profile) = &auth.reconnects {
            let registration = serde_json::from_value(profile.clone())
                .ok()
                .filter(Registration::is_valid)
                .ok_or_else(|| {
                    SetupError::new(
                        "registration",
                        "The saved ChatGPT sign-in registration is invalid.",
                    )
                })?;
            auth.save_registration(registration)?;
        }
        Ok(Arc::new(auth))
    }

    pub fn environment_id(&self) -> &str {
        &self.environment_id
    }

    async fn locked<T>(
        &self,
        task: impl Future<Output = Result<T, SetupError>>,
    ) -> Result<T, SetupError> {
        with_lock(self.store.lock_file(&self.key).as_deref(), task).await
    }

    fn sessions(&self) -> Result<Sessions, SetupError> {
        let failure = |detail| SetupError::new("read", detail);
        let saved = self
            .store
            .get(&self.key)
            .map_err(|_| failure("Could not read the saved ChatGPT connection."))?;
        let Some(saved) = saved else {
            return Ok(Sessions::default());
        };
        serde_json::from_slice::<Sessions>(&saved)
            .or_else(|_| {
                let only: Credentials = serde_json::from_slice(&saved)?;
                Ok(Sessions {
                    active_client_id: Some(only.client_id.clone()),
                    sessions: vec![only],
                })
            })
            .map_err(|_: serde_json::Error| {
                failure("The saved ChatGPT connection is invalid. Sign in again.")
            })
    }

    /// The connection in use.
    pub fn read(&self) -> Result<Option<Credentials>, SetupError> {
        Ok(self.sessions()?.active().cloned())
    }

    fn write_sessions(&self, sessions: &Sessions) -> Result<(), SetupError> {
        serde_json::to_vec(sessions)
            .map_err(std::io::Error::other)
            .and_then(|saved| self.store.set(&self.key, saved))
            .map_err(|_| SetupError::new("save", "Could not save the ChatGPT connection."))
    }

    fn registrations(&self) -> Result<Registrations, SetupError> {
        let failure = |detail| SetupError::new("registration", detail);
        let saved = self
            .store
            .get(&self.registration_key)
            .map_err(|_| failure("Could not read the ChatGPT sign-in registration. Try again."))?;
        let Some(saved) = saved else {
            return Ok(Registrations::default());
        };
        let read = serde_json::from_slice::<Registrations>(&saved).or_else(|_| {
            let only: Registration = serde_json::from_slice(&saved)?;
            Ok::<_, serde_json::Error>(Registrations {
                last_client_id: Some(only.client_id.clone()),
                profiles: vec![only],
            })
        });
        let mut saved = read
            .ok()
            .filter(|saved| saved.profiles.iter().all(Registration::is_valid))
            .ok_or_else(|| failure("The saved ChatGPT sign-in registration is invalid."))?;
        for (index, profile) in saved.profiles.iter_mut().enumerate() {
            profile
                .connection_label
                .get_or_insert_with(|| format!("Connection {}", index + 1));
        }
        let last = saved.last_client_id.clone();
        saved
            .profiles
            .sort_by_key(|profile| Some(&profile.client_id) != last.as_ref());
        Ok(saved)
    }

    fn write_registrations(
        &self,
        saved: &Registrations,
        operation: &str,
        failure: &str,
    ) -> Result<(), SetupError> {
        serde_json::to_vec(saved)
            .map_err(std::io::Error::other)
            .and_then(|saved| self.store.set(&self.registration_key, saved))
            .map_err(|_| SetupError::new(operation, failure))
    }

    fn save_registration(&self, mut profile: Registration) -> Result<(), SetupError> {
        let mut saved = self.registrations()?;
        let label = saved
            .of(&profile.client_id)
            .and_then(|known| known.connection_label.clone())
            .or_else(|| profile.connection_label.take());
        profile.connection_label = Some(label.unwrap_or_else(|| {
            let mut number = saved.profiles.len() + 1;
            loop {
                let label = format!("Connection {number}");
                let taken = |known: &Registration| known.connection_label.as_ref() == Some(&label);
                if !saved.profiles.iter().any(taken) {
                    return label;
                }
                number += 1;
            }
        }));
        saved
            .profiles
            .retain(|known| known.client_id != profile.client_id);
        saved.last_client_id = Some(profile.client_id.clone());
        saved.profiles.insert(0, profile);
        self.write_registrations(
            &saved,
            "registration",
            "Could not save the ChatGPT sign-in registration. Try again.",
        )
    }

    fn save(&self, record: Credentials, activate: bool) -> Result<(), SetupError> {
        let mut saved = self.sessions()?;
        saved
            .sessions
            .retain(|session| session.client_id != record.client_id);
        if activate {
            saved.active_client_id = Some(record.client_id.clone());
        }
        saved.sessions.push(record);
        self.write_sessions(&saved)
    }

    /// `remove`: the connection in use is forgotten; its registration stays for the next sign-in.
    fn remove(&self) -> Result<(), SetupError> {
        let mut saved = self.sessions()?;
        if let Some(active) = saved.active() {
            let profile = self.registrations()?.of(&active.client_id).cloned();
            if let Some(mut profile) =
                profile.filter(|profile| profile.subject.is_none() || profile.email.is_none())
            {
                profile.subject = Some(active.subject.clone());
                profile.email = Some(active.email.clone());
                self.save_registration(profile)?;
            }
        }
        let active = saved.active_client_id.take();
        saved
            .sessions
            .retain(|session| Some(&session.client_id) != active.as_ref());
        if saved.sessions.is_empty() {
            self.store.remove(&self.key).map_err(|_| {
                SetupError::new(
                    "disconnect",
                    "Could not clear the ChatGPT connection. Try again.",
                )
            })
        } else {
            self.write_sessions(&saved)
        }
    }

    async fn discover(&self) -> Result<Endpoints, ExchangeError> {
        if let Some(known) = lock(&self.cached).endpoints.clone() {
            return Ok(known);
        }
        let failure =
            |operation: &str, detail| ExchangeError::Setup(SetupError::new(operation, detail));
        let answer = http().get(DISCOVERY).send().await;
        let answer = answer.map_err(|_| ExchangeError::Transient(UNREACHABLE))?;
        if !answer.status().is_success() {
            return Err(if is_transient(answer.status()) {
                ExchangeError::Transient(UNREACHABLE)
            } else {
                failure("discover", UNREACHABLE)
            });
        }
        let found: Endpoints = answer
            .json()
            .await
            .map_err(|_| failure("discover", UNREACHABLE))?;
        let own = |url: &String| {
            Url::parse(url).is_ok_and(|url| url.origin().ascii_serialization() == ISSUER)
        };
        let trusted = found.issuer == ISSUER
            && [
                &found.authorization_endpoint,
                &found.token_endpoint,
                &found.jwks_uri,
            ]
            .into_iter()
            .chain(&found.revocation_endpoint)
            .all(own);
        if !trusted {
            return Err(failure(
                "verify",
                "ChatGPT sign-in configuration could not be verified.",
            ));
        }
        lock(&self.cached).endpoints = Some(found.clone());
        Ok(found)
    }

    /// `discover`, for everything but a token exchange.
    async fn endpoints(&self) -> Result<Endpoints, SetupError> {
        self.discover().await.map_err(|error| match error {
            ExchangeError::Transient(detail) => SetupError::new("discover", detail),
            ExchangeError::Setup(error) => error,
        })
    }

    async fn fetch_keys(&self, url: &str) -> Option<Vec<Value>> {
        let fetch = async {
            let answer = http().get(url).send().await.ok()?;
            if answer.status() != reqwest::StatusCode::OK {
                return None;
            }
            let mut set: Value = answer.json().await.ok()?;
            match set["keys"].take() {
                Value::Array(keys) => Some(keys),
                _ => None,
            }
        };
        let keys = tokio::time::timeout(KEYS_TIMEOUT, fetch).await.ok()??;
        lock(&self.cached).keys = Some((keys.clone(), now_ms() + KEYS_TTL_MS));
        Some(keys)
    }

    /// `verifyIdToken`: the token's claims, `None` when it is not to be trusted. An unknown key
    /// has the key set fetched once more, for a rotation.
    async fn verify_id_token(&self, token: &str, audience: &str) -> Option<Value> {
        let endpoints = self.endpoints().await.ok()?;
        let check = |keys: &[Value]| {
            chatgpt_token::verify(token, keys, &endpoints.issuer, audience, now_ms())
        };
        let known = lock(&self.cached).keys.clone();
        if let Some((keys, _)) = known.filter(|(_, expires)| *expires > now_ms()) {
            match check(&keys) {
                Err(Refused::KeyNotFound) => {}
                checked => return checked.ok(),
            }
        }
        check(&self.fetch_keys(&endpoints.jwks_uri).await?).ok()
    }

    /// `exchange`. No error carries the request, whose body holds the code or refresh token.
    async fn exchange(&self, fields: &[(&str, &str)]) -> Result<Tokens, ExchangeError> {
        let setup =
            |operation: &str, detail| ExchangeError::Setup(SetupError::new(operation, detail));
        let endpoints = self.discover().await?;
        let answer = http()
            .post(&endpoints.token_endpoint)
            .header("accept", "application/json")
            .form(fields)
            .send()
            .await
            .map_err(|_| ExchangeError::Transient(UNAVAILABLE))?;
        let status = answer.status();
        let refused = || {
            if is_transient(status) {
                ExchangeError::Transient(UNAVAILABLE)
            } else {
                setup(
                    "exchange",
                    "ChatGPT did not accept this sign-in. Try again.",
                )
            }
        };
        const INVALID: &str = "ChatGPT returned an invalid token response. Sign in again.";
        let body = answer.json::<Value>().await;
        if status.is_success() {
            let tokens = body.ok().and_then(Tokens::of);
            return tokens.ok_or_else(|| setup("exchange", INVALID));
        }
        let body = body.map_err(|_| refused())?;
        let code = body["error"].as_str().ok_or_else(refused)?;
        let grant = fields
            .iter()
            .find(|(name, _)| *name == "grant_type")
            .map(|(_, grant)| *grant);
        Err(match (grant, code) {
            (
                Some("refresh_token"),
                "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused",
            ) => setup(
                "refresh",
                "Your ChatGPT connection expired or was disconnected. Sign in again.",
            ),
            (_, "invalid_client") => setup(
                "client",
                "OpenAI rejected this app's client registration. Check the ChatGPT connection configuration.",
            ),
            (Some("authorization_code"), "invalid_grant") => {
                setup("code-expired", "This sign-in code expired. Start again.")
            }
            (_, "temporarily_unavailable" | "server_error") => {
                ExchangeError::Transient("ChatGPT could not complete sign-in. Try again.")
            }
            (_, "access_denied") => setup(
                "exchange",
                "ChatGPT sign-in was declined. Sign in again when you are ready.",
            ),
            _ => setup("exchange", "ChatGPT could not complete sign-in. Try again."),
        })
    }

    /// `methods`.
    pub fn methods(&self) -> Result<Vec<Value>, SetupError> {
        let mut saved = self.registrations()?;
        let sessions = self.sessions()?;
        let current = sessions
            .active()
            .map(|active| active.client_id.clone())
            .or_else(|| saved.last_client_id.clone());
        saved
            .profiles
            .sort_by_key(|profile| Some(&profile.client_id) != current.as_ref());
        let email = current
            .and_then(|current| saved.of(&current))
            .and_then(Registration::email);
        let mut first = json!({"id": "chatgpt", "name": "Sign in with ChatGPT",
            "description": email.map(|email| format!("Reconnect {email}."))});
        if let Some(email) = email {
            first["accountEmail"] = json!(email);
        }
        first["type"] = json!("agent");
        let mut methods = vec![
            first,
            json!({"id": CHANGE_ACCOUNT, "name": "Use a different ChatGPT account",
                "description": "Register a connection for another ChatGPT account.",
                "type": "agent"}),
        ];
        methods.extend(saved.profiles.iter().take(30).map(|profile| {
            let account = profile.email.as_ref().and_then(Option::as_deref);
            let label = profile.connection_label.as_deref().unwrap_or_default();
            let incomplete = profile.subject.is_none() && sessions.of(&profile.client_id).is_none();
            let mut method = json!({"id": format!("{PROFILE}{}", profile.client_id),
                "canRemove": incomplete,
                "name": format!("{} · {label}", account.unwrap_or("ChatGPT account"))});
            if let Some(email) = profile.email() {
                method["accountEmail"] = json!(email);
            }
            method["description"] = json!("Reuse this account's original sign-in registration.");
            method["type"] = json!("agent");
            method
        }));
        Ok(methods)
    }

    /// `removeMethod`.
    pub async fn remove_method(&self, method_id: &str) -> Result<(), SetupError> {
        let _changing = self.shared.changing.lock().await;
        let failure = |detail| SetupError::new("removeMethod", detail);
        self.locked(async {
            let mut saved = self.registrations()?;
            let sessions = self.sessions()?;
            let client_id = method_id.strip_prefix(PROFILE).unwrap_or_default();
            let removable = saved.of(client_id).is_some_and(|profile| {
                profile.subject.is_none() && sessions.of(client_id).is_none()
            });
            if !removable {
                return Err(failure(
                    "Only incomplete ChatGPT connections can be removed.",
                ));
            }
            saved
                .profiles
                .retain(|profile| profile.client_id != client_id);
            if saved.last_client_id.as_deref() == Some(client_id) {
                saved.last_client_id = saved
                    .profiles
                    .first()
                    .map(|profile| profile.client_id.clone());
            }
            self.write_registrations(
                &saved,
                "removeMethod",
                "Could not remove the saved ChatGPT connection. Try again.",
            )
        })
        .await
    }

    /// `authenticate`.
    pub async fn authenticate(&self, method: &str, ctx: FlowCtx) -> Result<(), SetupError> {
        let _changing = self.shared.changing.lock().await;
        let endpoints = self.endpoints().await?;
        let previous = self.read()?;
        let registrations = self.registrations()?;
        let selected = method
            .strip_prefix(PROFILE)
            .map(str::to_owned)
            .or_else(|| previous.as_ref().map(|previous| previous.client_id.clone()))
            .or_else(|| registrations.last_client_id.clone());
        let saved = selected
            .as_ref()
            .filter(|_| method != CHANGE_ACCOUNT)
            .and_then(|client_id| registrations.of(client_id));
        // A client registered for `localhost` cannot change that, so the account gets a new one.
        let is_legacy = |profile: &&Registration| {
            let uri = profile.redirect_uri.as_deref();
            uri.is_some_and(|uri| uri.contains("//localhost:"))
        };
        let registered = saved
            .filter(|profile| !is_legacy(profile))
            .map(|profile| profile.client_id.clone());
        let sessions = self.sessions()?;
        let session = selected
            .as_ref()
            .and_then(|client_id| sessions.of(client_id));
        let state = random_token(32)?;
        let nonce = random_token(32)?;
        let verifier = random_token(64)?;
        let page_nonce = random_token(24)?;
        let return_url = [&ctx.return_url, &self.default_return_url]
            .into_iter()
            .find_map(|url| return_url(url.as_deref()?));

        let used = Arc::new(AtomicBool::new(false));
        let (deliver, mut delivered) = mpsc::unbounded_channel::<Received>();
        let port = if ctx.callback_mode.as_deref() == Some("client") {
            let mut seed = [0; 2];
            let _ = getrandom::fill(&mut seed);
            49_152 + u16::from_ne_bytes(seed) % 16_384
        } else {
            let failure = || {
                SetupError::new(
                    "callback",
                    "Could not start the local sign-in callback. Try again.",
                )
            };
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|_| failure())?;
            let port = listener.local_addr().map_err(|_| failure())?.port();
            let serving = tokio::spawn(serve_callback(
                listener,
                state.clone(),
                used.clone(),
                deliver.clone(),
            ))
            .abort_handle();
            ctx.add_finalizer(async move { serving.abort() });
            port
        };
        // Only the port may vary between attempts; the exchange uses this exact address.
        let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");
        let hint = session
            .and_then(|session| session.id_token.as_deref())
            .or_else(|| self.reconnects.as_ref()?["idTokenHint"].as_str());
        // Not `Send`, so it ends before the next await.
        let query = {
            let mut query = Form::new(String::new());
            query.append_pair(
                "client_id",
                registered.as_deref().unwrap_or("dynamic_agent_client"),
            );
            if registered.is_some() {
                if let Some(email) = saved.and_then(Registration::email) {
                    query.append_pair("login_hint", email);
                }
                if let Some(hint) = hint.filter(|hint| !hint.is_empty()) {
                    query.append_pair("id_token_hint", hint);
                }
                if saved.is_some_and(|profile| profile.sharing_enabled == Some(false))
                    || session.is_some_and(|session| !session.shares_tokens())
                {
                    query.append_pair("prompt", "consent");
                }
            } else {
                query.append_pair("agent_name_hint", "T3 Code");
            }
            let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
            for (name, value) in [
                (
                    "ext_agent_host_id",
                    format!("urn:uuid:{}", self.environment_id).as_str(),
                ),
                ("response_type", "code"),
                ("redirect_uri", &redirect_uri),
                (
                    "scope",
                    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
                ),
                ("resource", RESOURCE),
                ("state", &state),
                ("nonce", &nonce),
                ("code_challenge_method", "S256"),
                ("code_challenge", &challenge),
            ] {
                query.append_pair(name, value);
            }
            query.finish()
        };
        let mut url = Url::parse(&endpoints.authorization_endpoint)
            .map_err(|_| SetupError::new("discover", UNREACHABLE))?;
        url.set_query(Some(&query));
        let interaction = json!({"type": "browser", "id": ctx.flow_id, "url": url.as_str(),
            "requiresConsent": false, "acceptsCallback": true});
        let complete = {
            let (redirect_uri, state, used) = (redirect_uri.clone(), state.clone(), used.clone());
            Arc::new(move |pasted: &str| {
                callback_url(pasted, &redirect_uri, &state)
                    .filter(|_| !used.swap(true, Ordering::SeqCst))
                    .and_then(|url| deliver.send(Received { url, browser: None }).ok())
                    .ok_or_else(|| {
                        SetupError::new(
                            "complete",
                            "This redirect URL does not belong to the active ChatGPT sign-in.",
                        )
                    })
            })
        };
        ctx.set_interaction(interaction, None, Some(complete));
        let received = delivered.recv().await.ok_or_else(|| {
            SetupError::new("callback", "ChatGPT sign-in could not be completed.")
        })?;
        let attempt = Attempt {
            registered,
            expected: saved.cloned(),
            previous,
            known: registrations.clone(),
            redirect_uri,
            verifier,
            nonce,
        };
        let done = self.finish(&received.url, attempt, &ctx).await;
        if let Some(mut browser) = received.browser {
            let page = callback_page(done.is_ok(), return_url.as_deref(), &page_nonce);
            let headers = format!(
                "content-type: text/html; charset=utf-8\r\ncache-control: no-store\r\nreferrer-policy: no-referrer\r\ncontent-security-policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'nonce-{page_nonce}'; base-uri 'none'; frame-ancestors 'none'\r\nx-content-type-options: nosniff\r\n"
            );
            respond(&mut browser, "200 OK", &headers, &page).await;
        }
        done
    }

    /// What follows the browser's return: the code is exchanged, the identity checked and saved.
    async fn finish(
        &self,
        returned: &Url,
        attempt: Attempt,
        ctx: &FlowCtx,
    ) -> Result<(), SetupError> {
        let failure = |operation: &str, detail| Err(SetupError::new(operation, detail));
        let query: BTreeMap<_, _> = returned.query_pairs().into_owned().collect();
        if let Some(error) = query.get("error") {
            let detail = if error == "access_denied" {
                "ChatGPT sign-in was declined. Sign in again when you are ready."
            } else {
                "ChatGPT sign-in could not be completed. Start again."
            };
            return failure("callback", detail);
        }
        let registered = attempt.registered.as_ref();
        let client_id = registered.or_else(|| query.get("client_id"));
        let (Some(code), Some(client_id)) = (
            query.get("code").filter(|code| !code.is_empty()),
            client_id
                .filter(|id| id.starts_with("oaiapp_"))
                .filter(|id| query.get("client_id").is_none_or(|named| named == *id)),
        ) else {
            return failure(
                "callback",
                "ChatGPT registration is incomplete. Start sign-in again.",
            );
        };
        ctx.verifying();
        let issued_at = now_ms() as f64;
        let fields = [
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("code_verifier", &attempt.verifier),
            ("redirect_uri", &attempt.redirect_uri),
            ("resource", RESOURCE),
        ];
        let tokens = match self.exchange(&fields).await {
            Ok(tokens) => tokens,
            Err(ExchangeError::Setup(error)) if error.operation == "code-expired" => {
                if registered.is_none() {
                    let started = Registration {
                        client_id: client_id.clone(),
                        subject: None,
                        connection_label: None,
                        sharing_enabled: None,
                        email: None,
                        redirect_uri: Some(attempt.redirect_uri.clone()),
                    };
                    self.locked(async { self.save_registration(started) })
                        .await?;
                }
                return failure(
                    "exchange",
                    "This sign-in code expired. Reconnect the saved ChatGPT profile to start a fresh sign-in.",
                );
            }
            Err(error) => return Err(error.into()),
        };
        let Some(id_token) = tokens.id_token.clone().filter(|token| !token.is_empty()) else {
            return failure(
                "verify",
                "ChatGPT did not return a verified identity. Sign in again.",
            );
        };
        let claims = self
            .verify_id_token(&id_token, client_id)
            .await
            .filter(|claims| claims["nonce"] == attempt.nonce.as_str());
        let Some(claims) = claims else {
            return failure(
                "verify",
                "ChatGPT sign-in could not be verified. Start again.",
            );
        };
        let subject = claims["sub"].as_str().unwrap_or_default().to_owned();
        let email = claims["email"].as_str().map(str::to_owned);
        // Subjects compare only within one client; a replaced legacy client is another.
        let previous = attempt.previous.as_ref();
        let expected = attempt
            .expected
            .as_ref()
            .and_then(|profile| profile.subject.as_ref())
            .or_else(|| {
                let same = previous.filter(|previous| Some(&previous.client_id) == registered);
                same.map(|previous| &previous.subject)
            })
            .filter(|subject| registered.is_some() && !subject.is_empty());
        if expected.is_some_and(|expected| *expected != subject) {
            return failure(
                "verify",
                "This sign-in returned a different ChatGPT account. Use the different-account sign-in option instead. Your saved connection is unchanged.",
            );
        }
        let conflicts = attempt.known.of(client_id).is_some_and(|known| {
            let moved = known.redirect_uri.as_ref().is_some_and(|uri| {
                // Every callback has one path and scheme, so only the host can differ.
                uri.contains("//localhost:")
            });
            let other = known.subject.as_ref();
            moved || other.is_some_and(|other| !other.is_empty() && *other != subject)
        });
        if conflicts {
            return failure(
                "verify",
                "ChatGPT returned a conflicting account registration. Start again.",
            );
        }
        if !tokens.is_bearer() {
            return failure(
                "verify",
                "ChatGPT returned an unsupported connection. Sign in again.",
            );
        }
        let endpoints = self.endpoints().await?;
        let record = Credentials {
            client_id: client_id.clone(),
            expires_at: issued_at + (tokens.expires_in * 1000) as f64,
            earliest_refresh_at: tokens.earliest(),
            scopes: tokens.scopes(),
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            subject: subject.clone(),
            email: email.clone(),
            id_token: Some(id_token),
            issuer: Some(endpoints.issuer),
        };
        let shares = record.shares_tokens();
        let registration = Registration {
            client_id: client_id.clone(),
            subject: Some(subject),
            connection_label: None,
            sharing_enabled: Some(shares),
            email: Some(email),
            redirect_uri: Some(attempt.redirect_uri.clone()),
        };
        self.locked(async {
            self.save_registration(registration)?;
            let activate = shares || self.read()?.is_none();
            self.save(record, activate)
        })
        .await?;
        if !shares {
            let other = previous.is_some_and(|previous| previous.client_id != *client_id);
            return failure(
                "sharing",
                if other {
                    "Token sharing was not enabled for the new account. Your existing ChatGPT connection is unchanged."
                } else {
                    "Signed in with ChatGPT, but token sharing is disabled. Sign in again and enable token sharing, or use another provider."
                },
            );
        }
        Ok(())
    }

    /// `access`: the connection in use, renewed when it is about to end. It runs to its end even
    /// when nobody waits any longer, so a token that was rotated is always saved.
    pub async fn access(
        self: &Arc<Self>,
        expected_profile: Option<String>,
    ) -> Result<Credentials, SetupError> {
        let auth = self.clone();
        let renewed = tokio::spawn(async move {
            let _changing = auth.shared.changing.lock().await;
            auth.locked(auth.current(expected_profile.as_deref())).await
        });
        renewed
            .await
            .unwrap_or_else(|_| Err(SetupError::new("refresh", NOT_RENEWED)))
    }

    async fn current(&self, expected_profile: Option<&str>) -> Result<Credentials, SetupError> {
        let failure = |operation: &str, detail| Err(SetupError::new(operation, detail));
        let Some(record) = self.read()? else {
            return failure("access", "Sign in with ChatGPT to use managed Codex.");
        };
        if expected_profile.is_some_and(|expected| record.profile_key() != expected) {
            return failure(
                "access",
                "The ChatGPT connection changed. Start a new session.",
            );
        }
        if !record.shares_tokens() {
            return failure(
                "sharing",
                "Token sharing is disabled. Sign in with ChatGPT and enable token sharing.",
            );
        }
        let now = now_ms() as f64;
        let valid = record.expires_at > now;
        if record.expires_at - now > RENEWAL_MARGIN_MS {
            return Ok(record);
        }
        if record.earliest_refresh_at.is_some_and(|at| at > now) {
            if valid {
                return Ok(record);
            }
            return failure(
                "refresh",
                "ChatGPT cannot renew this connection yet. Try again shortly.",
            );
        }
        let refresh_token = record.refresh_token.clone();
        let Some(refresh_token) = refresh_token.filter(|token| !token.is_empty()) else {
            if valid {
                return Ok(record);
            }
            self.remove()?;
            return failure("refresh", "Your ChatGPT connection expired. Sign in again.");
        };
        let fields = [
            ("grant_type", "refresh_token"),
            ("client_id", record.client_id.as_str()),
            ("refresh_token", &refresh_token),
            ("resource", RESOURCE),
        ];
        let exchanged = tokio::time::timeout(RENEWAL_TIMEOUT, self.exchange(&fields)).await;
        let tokens = match exchanged {
            Ok(Ok(tokens)) => tokens,
            Ok(Err(ExchangeError::Setup(error))) => match error.operation.as_str() {
                "refresh" => {
                    self.remove()?;
                    return failure("refresh", NOT_RENEWED);
                }
                "client" => return Err(error),
                _ => return failure("refresh", NOT_RENEWED),
            },
            // Codex asks again soon, so a token that still works does until then.
            Err(_) | Ok(Err(ExchangeError::Transient(_))) => {
                if record.expires_at > now_ms() as f64 {
                    return Ok(record);
                }
                return failure("refresh", NOT_RENEWED);
            }
        };
        if tokens.refresh_token.is_none() || !tokens.is_bearer() {
            return failure(
                "refresh",
                "ChatGPT returned an invalid renewal. Sign in again.",
            );
        }
        let record = Credentials {
            expires_at: now + (tokens.expires_in * 1000) as f64,
            earliest_refresh_at: tokens.earliest(),
            scopes: tokens.scopes(),
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            ..record
        };
        self.save(record.clone(), true)?;
        if !record.shares_tokens() {
            return failure(
                "sharing",
                "ChatGPT token sharing is no longer enabled. Sign in again.",
            );
        }
        if record.expires_at <= now_ms() as f64 {
            return failure("refresh", NOT_RENEWED);
        }
        Ok(record)
    }

    /// Asks OpenAI to end the connection: whether it did, and whether asking again could help.
    async fn revoke(&self, token: &str, client_id: &str) -> (bool, bool) {
        let ask = async {
            let endpoints = self.endpoints().await.ok()?;
            let Some(url) = endpoints.revocation_endpoint else {
                return Some((false, false));
            };
            let fields = [
                ("token", token),
                ("token_type_hint", "refresh_token"),
                ("client_id", client_id),
            ];
            let answer = http().post(url).form(&fields).send().await.ok()?;
            let status = answer.status();
            Some((status == reqwest::StatusCode::OK, status.is_server_error()))
        };
        let answer = tokio::time::timeout(REVOKE_TIMEOUT, ask).await;
        answer.ok().flatten().unwrap_or((false, true))
    }

    /// `logout`: signs out here whatever the outcome there; the text tells when that is unknown.
    pub async fn logout(&self) -> Result<Option<String>, SetupError> {
        let _changing = self.shared.changing.lock().await;
        self.locked(async {
            let credentials = self.read()?;
            let token = credentials.as_ref().and_then(|credentials| {
                let token = credentials.refresh_token.as_deref()?;
                (!token.is_empty()).then_some((token, credentials.client_id.as_str()))
            });
            let mut confirmed = token.is_none();
            if let Some((token, client_id)) = token {
                for wait in [Some(250), Some(1000), None] {
                    let retry;
                    (confirmed, retry) = self.revoke(token, client_id).await;
                    let Some(wait) = wait.filter(|_| !confirmed && retry) else {
                        break;
                    };
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                }
            }
            self.remove()?;
            Ok((!confirmed).then(|| {
                "Signed out locally. Remote revocation could not be confirmed. Disconnect the app in ChatGPT Settings.".to_owned()
            }))
        })
        .await
    }

    /// `reconnectProfile`: what another server needs to sign the same account in; `null` when
    /// there is no saved one to use.
    pub fn reconnect_profile(&self, method_id: &str) -> Result<Value, SetupError> {
        if method_id == CHANGE_ACCOUNT {
            return Ok(Value::Null);
        }
        let registrations = self.registrations()?;
        let sessions = self.sessions()?;
        let named = method_id.strip_prefix(PROFILE).map(str::to_owned);
        let active = sessions.active().map(|active| active.client_id.clone());
        let client_id = named
            .clone()
            .or(active)
            .or_else(|| registrations.last_client_id.clone());
        let client_id = client_id.unwrap_or_default();
        let Some(registration) = registrations.of(&client_id) else {
            if named.is_some() {
                return Err(SetupError::new(
                    "export",
                    "This saved connection is no longer available.",
                ));
            }
            return Ok(Value::Null);
        };
        let mut profile = wire_registration(registration);
        let session = sessions.of(&client_id);
        if let Some(hint) = session
            .and_then(|session| session.id_token.as_ref())
            .filter(|hint| !hint.is_empty())
        {
            profile["idTokenHint"] = json!(hint);
        }
        Ok(profile)
    }

    /// `exportProfile`: the finished sign-in, for the server it was made for.
    pub fn export_profile(&self) -> Result<Value, SetupError> {
        let registrations = self.registrations()?;
        let exported = self.read()?.and_then(|credentials| {
            let registration = registrations.of(&credentials.client_id)?;
            let (id_token, issuer) = (credentials.id_token.as_ref()?, credentials.issuer.as_ref()?);
            let number = |value: f64| serde_json::to_value(JsNumber(value)).unwrap_or_default();
            Some(
                json!({"registration": wire_registration(registration), "credentials": {
                "clientId": credentials.client_id, "accessToken": credentials.access_token,
                "refreshToken": credentials.refresh_token, "idToken": id_token, "issuer": issuer,
                "expiresAt": number(credentials.expires_at),
                "earliestRefreshAt": credentials.earliest_refresh_at.map(number),
                "scopes": credentials.scopes, "subject": credentials.subject,
                "email": credentials.email}}),
            )
        });
        exported.ok_or_else(|| {
            SetupError::new(
                "export",
                "Complete ChatGPT sign-in before transferring this connection.",
            )
        })
    }

    /// The first half of `importProfile`: a profile another server signed in, checked against
    /// OpenAI's keys. [`Self::save_import`] keeps it.
    pub async fn check_import(&self, profile: &Value) -> Result<Import, SetupError> {
        let failure = |detail| SetupError::new("import", detail);
        let endpoints = self.endpoints().await?;
        const INVALID: &str = "The transferred ChatGPT connection is invalid or expired.";
        let registration = serde_json::from_value::<Registration>(profile["registration"].clone())
            .ok()
            .filter(Registration::is_valid);
        let credentials = serde_json::from_value::<Credentials>(profile["credentials"].clone());
        let (Some(registration), Ok(credentials)) = (registration, credentials) else {
            return Err(failure(INVALID));
        };
        let id_token = credentials.id_token.as_deref().unwrap_or_default();
        if credentials.client_id != registration.client_id
            || credentials.issuer.as_ref() != Some(&endpoints.issuer)
            || !credentials.shares_tokens()
            || credentials.expires_at <= now_ms() as f64
        {
            return Err(failure(INVALID));
        }
        let claims = self
            .verify_id_token(id_token, &credentials.client_id)
            .await
            .ok_or_else(|| failure("The transferred ChatGPT identity could not be verified."))?;
        let email = json!(credentials.email);
        let matches = claims["sub"] == credentials.subject.as_str()
            && registration.subject.as_ref() == Some(&credentials.subject)
            && claims["email"] == email
            && registration
                .email
                .as_ref()
                .is_none_or(|own| *own == credentials.email);
        if !matches {
            return Err(failure(
                "The transferred ChatGPT identity does not match its profile.",
            ));
        }
        Ok(Import {
            registration,
            credentials,
        })
    }

    pub async fn save_import(&self, import: Import) -> Result<(), SetupError> {
        self.locked(async {
            let known = self.registrations()?;
            let known = known
                .of(&import.registration.client_id)
                .and_then(|known| known.subject.clone())
                .filter(|subject| !subject.is_empty());
            if known.is_some_and(|known| known != import.credentials.subject) {
                return Err(SetupError::new(
                    "import",
                    "The transferred identity conflicts with the saved ChatGPT connection.",
                ));
            }
            self.save_registration(import.registration)?;
            self.save(import.credentials, true)
        })
        .await
    }

    /// Held while a profile is imported, as every other change of the connection holds it.
    pub async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.shared.changing.lock().await
    }
}

pub(super) struct Import {
    registration: Registration,
    credentials: Credentials,
}

#[derive(Serialize)]
struct JsNumber(#[serde(serialize_with = "number")] f64);

/// `ChatGptReconnectProfile` in its own field order.
fn wire_registration(registration: &Registration) -> Value {
    let saved = serde_json::to_value(registration).unwrap_or_default();
    let mut profile = json!({});
    for key in [
        "clientId",
        "subject",
        "email",
        "redirectUri",
        "connectionLabel",
        "sharingEnabled",
    ] {
        if let Some(value) = saved.get(key) {
            profile[key] = value.clone();
        }
    }
    profile
}

/// What a sign-in started with.
struct Attempt {
    /// The client the account signs in with again, if it has one.
    registered: Option<String>,
    expected: Option<Registration>,
    previous: Option<Credentials>,
    known: Registrations,
    redirect_uri: String,
    verifier: String,
    nonce: String,
}

/// The browser's return, and the browser when it came back to this server.
struct Received {
    url: Url,
    browser: Option<TcpStream>,
}

async fn respond(stream: &mut TcpStream, status: &str, headers: &str, body: &str) {
    let answer = format!(
        "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(answer.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// The local callback of one sign-in. A stray request does not end it, so the real return still
/// lands.
async fn serve_callback(
    listener: TcpListener,
    state: String,
    used: Arc<AtomicBool>,
    deliver: mpsc::UnboundedSender<Received>,
) {
    let mut open = tokio::task::JoinSet::new();
    while let Ok((mut stream, _)) = listener.accept().await {
        let (state, used, deliver) = (state.clone(), used.clone(), deliver.clone());
        open.spawn(async move {
            let mut head = Vec::new();
            let mut chunk = [0; 4096];
            while !head.windows(4).any(|end| end == b"\r\n\r\n") {
                match stream.read(&mut chunk).await {
                    Ok(read) if read > 0 && head.len() < 64 * 1024 => {
                        head.extend_from_slice(&chunk[..read]);
                    }
                    _ => return,
                }
            }
            let head = String::from_utf8_lossy(&head);
            let mut line = head.lines().next().unwrap_or_default().split(' ');
            let (method, target) = (line.next(), line.next().unwrap_or("/"));
            const BASE: &str = "http://127.0.0.1/auth/callback";
            let url = Url::parse(BASE).and_then(|base| base.join(target)).ok();
            let url = url.filter(|url| url.path() == "/auth/callback");
            let Some(url) = url.filter(|_| method == Some("GET")) else {
                return respond(&mut stream, "404 Not Found", "", "").await;
            };
            if used.load(Ordering::SeqCst) {
                return respond(&mut stream, "410 Gone", "", "Sign-in is no longer active.").await;
            }
            match callback_url(url.as_str(), BASE, &state) {
                Some(_) if used.swap(true, Ordering::SeqCst) => {
                    respond(&mut stream, "410 Gone", "", "Sign-in is no longer active.").await;
                }
                Some(url) => {
                    let browser = Some(stream);
                    let _ = deliver.send(Received { url, browser });
                }
                None => {
                    let body = "This response does not belong to the active sign-in.";
                    respond(&mut stream, "400 Bad Request", "", body).await;
                }
            }
        });
        while open.try_join_next().is_some() {}
    }
}

/// `codexCallbackUrl`: the address a sign-in sent the browser back to, if it answers this one.
fn callback_url(value: &str, redirect_uri: &str, state: &str) -> Option<Url> {
    if value.len() > 16_384 {
        return None;
    }
    let expected = Url::parse(redirect_uri).ok()?;
    let pasted = value.trim();
    // An address bar can hide the scheme.
    let has_scheme = pasted.split_once("://").is_some_and(|(scheme, _)| {
        scheme.starts_with(|first: char| first.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    let callback = if has_scheme {
        Url::parse(pasted)
    } else {
        Url::parse(&format!("{}://{pasted}", expected.scheme()))
    }
    .ok()?;
    let all = |name: &str| -> Vec<String> {
        let pairs = callback.query_pairs().filter(|(key, _)| key == name);
        pairs.map(|(_, value)| value.into_owned()).collect()
    };
    let (codes, errors, clients) = (all("code"), all("error"), all("client_id"));
    let one = |values: &[String]| matches!(values, [value] if !value.is_empty());
    let is_client = |id: &String| {
        id.strip_prefix("oaiapp_").is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        })
    };
    let valid = callback.origin() == expected.origin()
        && callback.path() == expected.path()
        && callback.username().is_empty()
        && callback.password().is_none()
        && callback.fragment().is_none_or(str::is_empty)
        && all("state") == [state]
        && ((one(&codes) && errors.is_empty()) || (one(&errors) && codes.is_empty()))
        && clients.len() <= 1
        && clients.iter().all(is_client);
    valid.then_some(callback)
}

/// `providerAuthReturnUrl`: a T3 Code page to go back to, without anything else in its address.
fn return_url(value: &str) -> Option<String> {
    let mut url = Url::parse(value).ok()?;
    let desktop = matches!(url.scheme(), "t3code" | "t3code-dev") && url.host_str() == Some("app");
    let loopback = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "0.0.0.0" | "[::1]")
    );
    let web = matches!(url.scheme(), "http" | "https")
        && (loopback || url.origin().ascii_serialization() == "https://app.t3.codes");
    let path = url.path().to_owned();
    if !url.username().is_empty()
        || url.password().is_some()
        || !(desktop || web)
        || !(matches!(path.as_str(), "/welcome" | "/settings") || path.starts_with("/settings/"))
    {
        return None;
    }
    let known = [
        "machine",
        "project",
        "checkout",
        "environmentId",
        "instanceId",
    ];
    let pairs: Vec<_> = url.query_pairs().into_owned().collect();
    if pairs
        .iter()
        .any(|(key, _)| path == "/welcome" || !known.contains(&key.as_str()))
    {
        let kept = pairs
            .iter()
            .filter(|(key, _)| path != "/welcome" && known.contains(&key.as_str()));
        let query = Form::new(String::new()).extend_pairs(kept).finish();
        url.set_query(
            Some(&query)
                .filter(|query| !query.is_empty())
                .map(String::as_str),
        );
    }
    let agents = url.fragment().and_then(|hash| hash.strip_prefix("agents:"));
    let keeps_hash = path == "/welcome"
        && agents.is_some_and(|agent| {
            !agent.is_empty()
                && agent
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        });
    if !keeps_hash {
        url.set_fragment(None);
    }
    Some(url.into())
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// `codexAuthCallbackPage`.
fn callback_page(success: bool, destination: Option<&str>, nonce: &str) -> String {
    let destination = destination.map(escape_html);
    let title = if success {
        "You're signed in"
    } else {
        "Sign-in couldn't finish"
    };
    let description = match (success, &destination) {
        (true, Some(_)) => "Returning to T3 Code. You're ready to continue.",
        (true, None) => "Return to T3 Code to continue. You can close this tab.",
        (false, _) => "Return to T3 Code and try signing in again.",
    };
    let title = escape_html(title);
    let refresh = destination
        .as_ref()
        .filter(|_| success)
        .map(|to| format!(r#"<meta http-equiv="refresh" content="1;url={to}">"#))
        .unwrap_or_default();
    let link = destination
        .map(|to| format!(r#"<a href="{to}">Return to T3 Code</a>"#))
        .unwrap_or_default();
    let pick = |yes, no| if success { yes } else { no };
    let path = pick(
        r#"<path d="m5 12 4 4L19 6"/>"#,
        r#"<path d="m6 6 12 12M6 18 18 6"/>"#,
    );
    include_str!("chatgpt_callback.html")
        .trim_end()
        .replace("{{title}}", &title)
        .replace("{{refresh}}", &refresh)
        .replace("{{light}}", pick("#ecfdf5", "#fef2f2"))
        .replace("{{light-ink}}", pick("#059669", "#dc2626"))
        .replace("{{dark}}", pick("#064e3b", "#450a0a"))
        .replace("{{dark-ink}}", pick("#34d399", "#f87171"))
        .replace("{{path}}", path)
        .replace("{{description}}", description)
        .replace("{{link}}", &link)
        .replace("{{nonce}}", &escape_html(nonce))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_return_address_is_a_page_of_t3_code_and_nothing_more() {
        let cases = [
            (
                "http://localhost:5733/welcome?x=1#agents:codex",
                Some("http://localhost:5733/welcome#agents:codex"),
            ),
            (
                "https://app.t3.codes/settings/providers?machine=a&token=b#x",
                Some("https://app.t3.codes/settings/providers?machine=a"),
            ),
            ("t3code://app/settings", Some("t3code://app/settings")),
            ("https://evil.example/settings", None),
            ("http://localhost/thread/1", None),
            ("http://user@localhost/settings", None),
        ];
        for (value, expected) in cases {
            assert_eq!(return_url(value).as_deref(), expected, "{value}");
        }
    }

    #[test]
    fn only_the_answer_to_this_sign_in_is_taken() {
        let base = "http://127.0.0.1:5000/auth/callback";
        let taken = |value: &str| callback_url(value, base, "s1").is_some();
        assert!(taken(&format!("{base}?code=c&state=s1&client_id=oaiapp_1")));
        assert!(taken(
            "127.0.0.1:5000/auth/callback?error=access_denied&state=s1"
        ));
        for query in [
            "?code=c&state=s2",
            "?code=c&state=s1&state=s1",
            "?code=c&error=e&state=s1",
            "?code=c&state=s1&client_id=evil",
            "?code=c&state=s1#x",
            "?state=s1",
        ] {
            assert!(!taken(&format!("{base}{query}")), "{query}");
        }
        assert!(!taken(
            "http://127.0.0.1:5001/auth/callback?code=c&state=s1"
        ));
    }
}
