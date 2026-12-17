//! Grok Build browser sign-in (`packages/provider-cursor/src/server/auth.ts`) and the credentials
//! it saves (`credentialStore.ts`). The Cursor SDK's `Cursor.auth.login` is ported here: a
//! PKCE-style handshake, `/auth/poll` until the browser finishes, then a named, expiring user API
//! key minted over Connect (`DashboardService/CreateUserApiKey`), kept in the server's secret
//! store under the instance's `provider-auth-*` binding, the same bytes Node writes.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc};

use super::auth_flow::{SetupError, StopSessions};
use super::lock;
use super::status::Status;
use crate::secrets::SecretStore;

const TIMEOUT: Duration = Duration::from_secs(300);
const API_KEY_TTL_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// `ProviderCredentialStore.make("cursor", instanceId)`'s secret name.
pub(crate) fn credential_key(instance_id: &str) -> String {
    let driver = "cursor";
    let digest = Sha256::digest(format!("{}:{driver}{instance_id}", driver.len()).as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("provider-auth-{hex}")
}

/// The stored credentials when they decode as Node's `Credentials` schema.
fn decode(bytes: &[u8]) -> Option<Value> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let finite = |v: &Value| v.as_f64().is_some_and(f64::is_finite);
    let valid = value["version"] == 1
        && value["backendUrl"].is_string()
        && value["apiKey"].is_string()
        && finite(&value["createdAtMs"])
        && value.get("apiKeyExpiresAtMs").is_none_or(finite)
        && value.get("email").is_none_or(Value::is_string);
    valid.then_some(value)
}

/// `readStoredCursorApiKey`: the unexpired key from this instance's T3 sign-in.
pub(crate) fn stored_api_key(secrets_dir: &Path, instance_id: &str) -> Option<String> {
    let bytes = SecretStore::new(secrets_dir.to_path_buf())
        .get(&credential_key(instance_id))
        .ok()??;
    let credentials = decode(&bytes)?;
    let unexpired = credentials["apiKeyExpiresAtMs"]
        .as_f64()
        .is_none_or(|expires| expires > crate::time::now_ms() as f64);
    unexpired
        .then(|| credentials["apiKey"].as_str().map(str::to_owned))
        .flatten()
}

/// The instance's own `CURSOR_API_KEY` (which turns browser sign-in off).
pub(crate) fn configured_key(instance: &Value) -> Option<String> {
    super::cursor::instance_env_value(instance, "CURSOR_API_KEY")
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
}

/// `auth.readApiKey`: the configured key, else the stored sign-in.
pub(crate) fn api_key(secrets_dir: &Path, instance_id: &str, instance: &Value) -> Option<String> {
    configured_key(instance).or_else(|| stored_api_key(secrets_dir, instance_id))
}

/// `makeCursorCredentialStore`'s migration of the pre-secret-store file
/// (`<stateDir>/provider-auth/<instance>/cursor.json`).
pub(crate) fn migrate_legacy(state_dir: &Path, instance_id: &str) {
    let legacy = state_dir
        .join("provider-auth")
        .join(crate::forge::remote::encode_uri_component(instance_id))
        .join("cursor.json");
    let Ok(text) = std::fs::read_to_string(&legacy) else {
        return;
    };
    let store = SecretStore::new(state_dir.join("secrets"));
    let key = credential_key(instance_id);
    let stored_is_valid = store
        .get(&key)
        .ok()
        .flatten()
        .is_some_and(|bytes| decode(&bytes).is_some());
    if !stored_is_valid
        && decode(text.as_bytes()).is_some()
        && store.set(&key, text.as_bytes()).is_err()
    {
        eprintln!("cursor: Could not migrate legacy Cursor credentials");
        return;
    }
    if std::fs::remove_file(&legacy).is_err() {
        eprintln!("cursor: Could not migrate legacy Cursor credentials");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Idle,
    Login,
    Stopping,
    Closed,
}

struct Active {
    id: String,
    owner: String,
    task: Option<tokio::task::AbortHandle>,
}

struct Inner {
    operation: Operation,
    active: Option<Active>,
    owner: Option<String>,
    state: Value,
}

pub(crate) struct CursorAuth {
    pub instance_id: String,
    pub binding: (&'static str, String),
    display_name: String,
    enabled: bool,
    configured: bool,
    secrets: SecretStore,
    status: Arc<Status>,
    /// `lock`: start, the link and result commits, and the first half of cancel and logout.
    gate: tokio::sync::Mutex<()>,
    inner: Mutex<Inner>,
    changes: broadcast::Sender<(Option<String>, Value)>,
}

fn setup(operation: &str, detail: &str) -> SetupError {
    SetupError::new(operation, detail)
}

impl CursorAuth {
    pub fn new(
        instance_id: &str,
        entry: &Value,
        state_dir: &Path,
        status: Arc<Status>,
    ) -> Arc<Self> {
        migrate_legacy(state_dir, instance_id);
        let key = credential_key(instance_id);
        Arc::new(Self {
            instance_id: instance_id.to_owned(),
            binding: ("t3", key),
            display_name: entry["displayName"]
                .as_str()
                .unwrap_or("Grok Build")
                .to_owned(),
            enabled: entry["enabled"] != false,
            configured: configured_key(entry).is_some(),
            secrets: SecretStore::new(state_dir.join("secrets")),
            status,
            gate: tokio::sync::Mutex::new(()),
            inner: Mutex::new(Inner {
                operation: Operation::Idle,
                active: None,
                owner: None,
                state: Self::empty_state(instance_id),
            }),
            changes: broadcast::channel(256).0,
        })
    }

    fn empty_state(instance_id: &str) -> Value {
        json!({"instanceId": instance_id, "phase": "idle", "flowId": null,
            "authorizationUrl": null, "expiresAt": null, "message": null})
    }

    fn set_locked(&self, inner: &mut Inner, owner: Option<String>, state: Value) {
        inner.owner = owner.clone();
        inner.state = state.clone();
        let _ = self.changes.send((owner, state));
    }

    /// `publish`: the flow's owner and a patch over the current state.
    fn publish_locked(&self, inner: &mut Inner, owner: &str, patch: &[(&str, Value)]) {
        let mut state = inner.state.clone();
        for (key, value) in patch {
            state[*key] = value.clone();
        }
        self.set_locked(inner, Some(owner.to_owned()), state);
    }

    pub fn is_changing(&self) -> bool {
        lock(&self.inner).operation != Operation::Idle
    }

    pub async fn start(
        self: &Arc<Self>,
        owner: &str,
        stop: StopSessions,
    ) -> Result<Value, SetupError> {
        let _gate = self.gate.lock().await;
        if !self.enabled {
            return Err(setup("start", "Enable Grok Build before signing in."));
        }
        if self.configured {
            return Err(setup(
                "start",
                "Remove CURSOR_API_KEY from this provider's environment before using browser sign-in.",
            ));
        }
        let mut inner = lock(&self.inner);
        if inner.operation == Operation::Login
            && inner
                .active
                .as_ref()
                .is_some_and(|active| active.owner == owner)
        {
            return Ok(inner.state.clone());
        }
        if inner.operation != Operation::Idle {
            return Err(setup("start", "Grok Build setup is already in progress."));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let expires_at =
            crate::time::format_iso(crate::time::now_ms() + TIMEOUT.as_millis() as i64);
        let mut state = Self::empty_state(&self.instance_id);
        state["phase"] = json!("starting");
        state["flowId"] = json!(id);
        state["expiresAt"] = json!(expires_at);
        state["message"] = json!("Starting Grok Build sign-in.");
        inner.active = Some(Active {
            id: id.clone(),
            owner: owner.to_owned(),
            task: None,
        });
        inner.operation = Operation::Login;
        self.set_locked(&mut inner, Some(owner.to_owned()), state.clone());
        let auth = self.clone();
        let flow_id = id.clone();
        let task = tokio::spawn(async move { auth.run(flow_id, stop).await });
        if let Some(active) = inner.active.as_mut().filter(|active| active.id == id) {
            active.task = Some(task.abort_handle());
        }
        Ok(state)
    }

    async fn run(self: Arc<Self>, flow_id: String, stop: StopSessions) {
        let result = match tokio::time::timeout(TIMEOUT, self.login(&flow_id, stop)).await {
            Ok(result) => result,
            Err(_) => Err(setup(
                "start",
                "Grok Build sign-in expired. Start sign-in again.",
            )),
        };
        if let Err(error) = &result {
            eprintln!("cursor: Cursor sign-in failed: {}", error.detail);
        }
        let _gate = self.gate.lock().await;
        let mut inner = lock(&self.inner);
        let Some(active) = inner.active.take_if(|active| active.id == flow_id) else {
            return;
        };
        inner.operation = Operation::Idle;
        let message = match &result {
            Ok(()) => "Signed in with Grok Build.".to_owned(),
            Err(error) => error.detail.clone(),
        };
        self.publish_locked(
            &mut inner,
            &active.owner,
            &[
                (
                    "phase",
                    json!(if result.is_ok() {
                        "succeeded"
                    } else {
                        "failed"
                    }),
                ),
                ("authorizationUrl", Value::Null),
                ("expiresAt", Value::Null),
                ("message", json!(message)),
            ],
        );
    }

    fn is_active(&self, inner: &Inner, flow_id: &str) -> Option<String> {
        inner
            .active
            .as_ref()
            .filter(|active| active.id == flow_id)
            .map(|active| active.owner.clone())
    }

    /// `runLogin`.
    async fn login(&self, flow_id: &str, stop: StopSessions) -> Result<(), SetupError> {
        stop.await?;
        let api = env_url("CURSOR_BACKEND_URL", "https://api2.cursor.sh");
        let website = env_url("CURSOR_WEBSITE_URL", "https://cursor.com");
        let handshake = handshake(&website);
        {
            let _gate = self.gate.lock().await;
            let mut inner = lock(&self.inner);
            if let Some(owner) = self.is_active(&inner, flow_id) {
                self.publish_locked(
                    &mut inner,
                    &owner,
                    &[
                        ("phase", json!("waiting")),
                        ("authorizationUrl", json!(handshake.login_url)),
                        (
                            "message",
                            json!(
                                "Open the Grok Build sign-in page and finish signing in. This page updates automatically."
                            ),
                        ),
                    ],
                );
            }
        }
        let client = reqwest::Client::builder().build().map_err(|_| {
            setup(
                "start",
                "Could not load the Cursor SDK. Try signing in again.",
            )
        })?;
        let Some(access_token) = poll(&client, &api, &handshake.uuid, &handshake.verifier).await
        else {
            return Err(setup(
                "start",
                "Grok Build sign-in failed or timed out. Check that this machine can reach Grok Build, then start sign-in again.",
            ));
        };
        let expires_at_ms = crate::time::now_ms() + API_KEY_TTL_MS;
        let name = format!("T3 Code - {}", self.display_name);
        let minted = mint_api_key(&client, &api, &access_token, &name, expires_at_ms).await?;
        let email = get_me_email(&client, &api, &access_token).await;
        let mut credentials = json!({"version": 1, "backendUrl": api, "apiKey": minted,
            "createdAtMs": crate::time::now_ms(), "apiKeyExpiresAtMs": expires_at_ms});
        if let Some(email) = email {
            credentials["email"] = json!(email);
        }
        let _gate = self.gate.lock().await;
        {
            let mut inner = lock(&self.inner);
            let Some(owner) = self.is_active(&inner, flow_id) else {
                return Ok(());
            };
            self.publish_locked(
                &mut inner,
                &owner,
                &[
                    ("phase", json!("verifying")),
                    ("authorizationUrl", Value::Null),
                    ("message", json!("Checking Grok Build sign-in.")),
                ],
            );
        }
        self.secrets
            .set(&self.binding.1, credentials.to_string().as_bytes())
            .map_err(|_| setup("start", "Could not save the Grok Build sign-in. Try again."))?;
        if let Err(error) = self.on_changed(true).await {
            self.secrets.remove(&self.binding.1).map_err(|_| {
                setup(
                    "start",
                    "Could not clear the rejected Grok Build sign-in. Try signing out.",
                )
            })?;
            return Err(error);
        }
        Ok(())
    }

    /// `onChanged`: the status is probed again; a new sign-in must come out authenticated.
    async fn on_changed(&self, signed_in: bool) -> Result<(), SetupError> {
        let providers = self.status.refresh_only(Some(&self.instance_id)).await;
        if !signed_in {
            return Ok(());
        }
        let provider = providers
            .iter()
            .find(|provider| provider["instanceId"] == self.instance_id.as_str());
        match provider {
            Some(provider) if provider["auth"]["status"] == "authenticated" => Ok(()),
            provider => Err(setup(
                "start",
                provider
                    .and_then(|provider| provider["message"].as_str())
                    .unwrap_or("Could not verify the Grok Build sign-in. Try again."),
            )),
        }
    }

    pub async fn cancel(&self, owner: &str, flow_id: &str) -> Result<Value, SetupError> {
        let task = {
            let _gate = self.gate.lock().await;
            let mut inner = lock(&self.inner);
            let Some(active) = inner
                .active
                .take_if(|active| active.owner == owner && active.id == flow_id)
            else {
                return Err(setup(
                    "cancel",
                    "This sign-in is no longer active in this client.",
                ));
            };
            inner.operation = Operation::Stopping;
            self.publish_locked(
                &mut inner,
                &active.owner,
                &[
                    ("phase", json!("cancelled")),
                    ("authorizationUrl", Value::Null),
                    ("expiresAt", Value::Null),
                    ("message", json!("Grok Build sign-in was cancelled.")),
                ],
            );
            active.task
        };
        if let Some(task) = task {
            task.abort();
        }
        let mut inner = lock(&self.inner);
        inner.operation = Operation::Idle;
        Ok(inner.state.clone())
    }

    pub async fn logout(&self, stop: StopSessions) -> Result<Value, SetupError> {
        let task = {
            let _gate = self.gate.lock().await;
            if self.configured {
                return Err(setup(
                    "logout",
                    "Remove CURSOR_API_KEY from this provider's environment to disconnect it.",
                ));
            }
            let mut inner = lock(&self.inner);
            if !matches!(inner.operation, Operation::Idle | Operation::Login) {
                return Err(setup("logout", "Grok Build setup is already stopping."));
            }
            inner.operation = Operation::Stopping;
            inner.active.take().and_then(|active| active.task)
        };
        if let Some(task) = task {
            task.abort();
        }
        let result = async {
            stop.await?;
            self.secrets.remove(&self.binding.1).map_err(|_| {
                setup(
                    "logout",
                    "Could not clear the Grok Build sign-in. Try again.",
                )
            })?;
            self.on_changed(false).await
        }
        .await;
        let mut inner = lock(&self.inner);
        inner.operation = Operation::Idle;
        let mut state = Self::empty_state(&self.instance_id);
        state["phase"] = json!(if result.is_ok() { "idle" } else { "failed" });
        state["message"] = json!(if result.is_ok() {
            "Signed out of Grok Build."
        } else {
            "Grok Build sign-out failed. Try again."
        });
        self.set_locked(&mut inner, None, state.clone());
        result.map(|()| state)
    }

    /// `subscribe`: the state with the one method and the browser link as an interaction.
    pub fn subscribe(self: &Arc<Self>, owner: &str) -> mpsc::Receiver<Vec<Value>> {
        let (tx, rx) = mpsc::channel(64);
        let (mut changes, current) = {
            let inner = lock(&self.inner);
            (
                self.changes.subscribe(),
                (inner.owner.clone(), inner.state.clone()),
            )
        };
        let auth = self.clone();
        let owner = owner.to_owned();
        tokio::spawn(async move {
            if tx.send(vec![auth.view(&owner, current)]).await.is_err() {
                return;
            }
            loop {
                let next = tokio::select! {
                    next = changes.recv() => next,
                    () = tx.closed() => return,
                };
                match next {
                    Ok(change) => {
                        if tx.send(vec![auth.view(&owner, change)]).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        rx
    }

    fn view(&self, owner: &str, (state_owner, mut state): (Option<String>, Value)) -> Value {
        let interaction = match (&state["authorizationUrl"], &state["flowId"]) {
            (Value::String(url), Value::String(id))
                if state["phase"] == "waiting" && !url.is_empty() && !id.is_empty() =>
            {
                json!({"type": "browser", "id": id, "url": url, "requiresConsent": false})
            }
            _ => Value::Null,
        };
        state["credentialOwner"] = json!("t3");
        state["methods"] = json!([{"id": "browser", "name": "Sign in with Grok Build",
            "description": null, "type": "agent"}]);
        state["interaction"] = interaction;
        if state_owner.is_none() || state_owner.as_deref() == Some(owner) {
            return state;
        }
        state["interaction"] = Value::Null;
        state["flowId"] = Value::Null;
        state["authorizationUrl"] = Value::Null;
        state["expiresAt"] = Value::Null;
        if lock(&self.inner).active.is_some() {
            state["message"] = json!("Sign-in is in progress in another client.");
        }
        state
    }

    /// The instance's scope closing (settings rebuilt it): a running sign-in stops.
    pub fn close(&self) {
        let mut inner = lock(&self.inner);
        inner.operation = Operation::Closed;
        if let Some(task) = inner.active.take().and_then(|active| active.task) {
            task.abort();
        }
    }
}

fn env_url(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .unwrap_or_else(|| default.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

struct Handshake {
    uuid: String,
    verifier: String,
    login_url: String,
}

fn base64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// `createLoginHandshake`.
fn handshake(website: &str) -> Handshake {
    let mut random = [0u8; 32];
    let _ = getrandom::fill(&mut random);
    let verifier = base64url(&random);
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    let uuid = uuid::Uuid::new_v4().to_string();
    Handshake {
        login_url: format!(
            "{website}/loginDeepControl?challenge={challenge}&uuid={uuid}&mode=login&redirectTarget=sdk"
        ),
        uuid,
        verifier,
    }
}

/// A backend's "route not found" 404 body.
fn route_not_found(text: &str) -> bool {
    if !text.starts_with('{') {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    value["message"].as_str().is_some_and(|message| {
        let route = message
            .strip_prefix("Route ")
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(verb, _)| {
                !verb.is_empty() && verb.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
        route && message.contains("not found")
    })
}

/// `pollForLoginTokens`: the access token once the browser finishes, `None` on timeout or after
/// three failures in a row.
async fn poll(client: &reqwest::Client, api: &str, uuid: &str, verifier: &str) -> Option<String> {
    let mut failures = 0;
    let mut get = false;
    let mut pending_seen = false;
    for attempt in 0..150 {
        let delay = Duration::from_millis((1000.0 * 1.2f64.powi(attempt)).min(10_000.0) as u64);
        let request = if get {
            client
                .get(format!(
                    "{api}/auth/poll?uuid={}&verifier={}",
                    crate::forge::remote::encode_uri_component(uuid),
                    crate::forge::remote::encode_uri_component(verifier)
                ))
                .header("accept", "application/json")
        } else {
            client
                .post(format!("{api}/auth/poll"))
                .header("accept", "application/json")
                .json(&json!({"uuid": uuid, "verifier": verifier}))
        };
        let response = match request.send().await {
            Ok(response) => response,
            Err(_) => {
                failures += 1;
                if failures >= 3 {
                    return None;
                }
                tokio::time::sleep(delay).await;
                continue;
            }
        };
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            if !pending_seen {
                let text = response.text().await.unwrap_or_default();
                let text = text.trim();
                if !get && text != "Not found" {
                    get = true;
                    eprintln!(
                        "cursor: {api} has no POST /auth/poll; falling back to GET, which puts the single-use login verifier in the request URL"
                    );
                    continue;
                }
                if get && route_not_found(text) {
                    return None;
                }
                pending_seen = true;
            }
            failures = 0;
            tokio::time::sleep(delay).await;
            continue;
        }
        if !response.status().is_success() {
            failures += 1;
            if failures >= 3 {
                return None;
            }
            tokio::time::sleep(delay).await;
            continue;
        }
        let body = match response.json::<Value>().await {
            Ok(body) => body,
            Err(_) => {
                failures += 1;
                if failures >= 3 {
                    return None;
                }
                tokio::time::sleep(delay).await;
                continue;
            }
        };
        return match (&body["accessToken"], &body["refreshToken"]) {
            (Value::String(access), Value::String(_)) => Some(access.clone()),
            _ => None,
        };
    }
    None
}

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A proto message's first string at `field`.
fn proto_string(data: &[u8], field: u64) -> Option<String> {
    let mut i = 0;
    let read_varint = |i: &mut usize| -> Option<u64> {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let byte = *data.get(*i)?;
            *i += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(value);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    };
    while i < data.len() {
        let key = read_varint(&mut i)?;
        match key & 7 {
            0 => {
                read_varint(&mut i)?;
            }
            1 => i += 8,
            2 => {
                let length = read_varint(&mut i)? as usize;
                let bytes = data.get(i..i + length)?;
                i += length;
                if key >> 3 == field {
                    return String::from_utf8(bytes.to_vec()).ok();
                }
            }
            5 => i += 4,
            _ => return None,
        }
    }
    None
}

/// A Connect unary call in binary proto with the session token.
async fn connect_call(
    client: &reqwest::Client,
    api: &str,
    method: &str,
    token: &str,
    body: Vec<u8>,
) -> Result<Vec<u8>, ()> {
    let response = client
        .post(format!("{api}/aiserver.v1.DashboardService/{method}"))
        .header("content-type", "application/proto")
        .header("connect-protocol-version", "1")
        .bearer_auth(token)
        .body(body)
        .send()
        .await
        .map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    response
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|_| ())
}

/// `mintUserApiKey`'s `CreateUserApiKey`.
async fn mint_api_key(
    client: &reqwest::Client,
    api: &str,
    token: &str,
    name: &str,
    expires_at_ms: i64,
) -> Result<String, SetupError> {
    let mut body = vec![0x0a];
    varint(&mut body, name.len() as u64);
    body.extend_from_slice(name.as_bytes());
    body.push(0x18);
    varint(&mut body, expires_at_ms as u64);
    let reply = connect_call(client, api, "CreateUserApiKey", token, body)
        .await
        .map_err(|()| {
            setup(
                "start",
                "Grok Build signed you in but could not create an API key. Your team's settings may restrict API keys: ask a team admin, or add CURSOR_API_KEY in provider settings.",
            )
        })?;
    proto_string(&reply, 1)
        .filter(|key| !key.is_empty())
        .ok_or_else(|| setup("start", "Grok Build sign-in failed. Start sign-in again."))
}

/// `GetMe`'s email; a failed lookup leaves it out.
async fn get_me_email(client: &reqwest::Client, api: &str, token: &str) -> Option<String> {
    let reply = connect_call(client, api, "GetMe", token, Vec::new())
        .await
        .ok()?;
    proto_string(&reply, 3).filter(|email| !email.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_key_hashes_the_driver_and_instance() {
        let digest = Sha256::digest(b"6:cursorcursor");
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(credential_key("cursor"), format!("provider-auth-{hex}"));
    }

    #[test]
    fn route_not_found_matches_the_backend_message() {
        assert!(route_not_found(
            r#"{"message":"Route GET:/auth/poll not found"}"#
        ));
        assert!(!route_not_found("Not found"));
        assert!(!route_not_found(r#"{"message":"pending"}"#));
    }

    #[test]
    fn proto_string_reads_a_field() {
        let mut data = vec![0x08, 0x05, 0x1a, 0x03];
        data.extend_from_slice(b"a@b");
        assert_eq!(proto_string(&data, 3).as_deref(), Some("a@b"));
        assert_eq!(proto_string(&data, 1), None);
    }
}
