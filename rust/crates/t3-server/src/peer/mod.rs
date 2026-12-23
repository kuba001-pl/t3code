//! Linked environments (`apps/server/src/peer/`): this environment signs in to another one's
//! `/mcp` as an outside agent, with a pairing code from it, so agents here can work there. The
//! session token stays in the secret store; `peer_environment_links` keeps the rest.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{OptionalExtension as _, Row, params};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

pub mod client;
pub mod delegation;
pub mod forward;
pub mod handoff;
pub mod hosts;
pub mod pairing;
pub mod relay;
pub mod requests;
pub mod rpc;
pub mod serve;

use crate::SharedState;
use crate::host::managed_policy::links_disabled;
use crate::secrets::SecretStore;
use crate::time;

/// The redirect registered for a link. Nothing listens there: the code comes in the answer.
const REDIRECT_URI: &str = "http://127.0.0.1/t3code-peer-link";
const SOFTWARE_ID: &str = "t3code-peer-link";
/// What a link's session is called in the peer's Connections, before this environment's label.
pub const CLIENT_NAME_PREFIX: &str = "T3 Code · ";
const LIST_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// `PeerLink`, times as epoch milliseconds.
#[derive(Clone, Debug)]
pub struct Link {
    pub environment_id: String,
    pub label: String,
    pub urls: Vec<String>,
    pub access: String,
    pub linked_at: i64,
    pub expires_at: i64,
    pub last_reached_at: Option<i64>,
    pub last_error: Option<String>,
}

impl Link {
    pub fn to_json(&self) -> Value {
        json!({
            "environmentId": self.environment_id,
            "label": self.label,
            "urls": self.urls,
            "access": self.access,
            "linkedAt": time::format_iso(self.linked_at),
            "expiresAt": time::format_iso(self.expires_at),
            "lastReachedAt": self.last_reached_at.map(time::format_iso),
            "lastError": self.last_error,
        })
    }

    fn expired(&self) -> bool {
        self.expires_at <= time::now_ms()
    }

    fn summary(&self, status: &str) -> Value {
        let mut link = self.to_json();
        link["status"] = json!(status);
        link
    }
}

/// `PeerLinkError`.
#[derive(Clone, Debug)]
pub struct LinkError {
    pub reason: &'static str,
    pub message: String,
    pub answered_as: Option<String>,
    pub cause: Option<Box<Value>>,
}

impl LinkError {
    pub fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            answered_as: None,
            cause: None,
        }
    }

    fn storage(cause: impl std::fmt::Display) -> Self {
        eprintln!("peer: link storage failed: {cause}");
        Self {
            cause: Some(Box::new(crate::workspace::wire::error_defect(
                cause.to_string(),
            ))),
            ..Self::new(
                "storage",
                "Linked environments could not be read or saved here. The server log has details.",
            )
        }
    }

    pub fn to_json(&self) -> Value {
        let mut error = json!({
            "_tag": "PeerLinkError", "reason": self.reason, "message": self.message,
        });
        if let Some(label) = &self.answered_as {
            error["answeredAs"] = json!(label);
        }
        if let Some(cause) = &self.cause {
            error["cause"] = Value::clone(cause);
        }
        error
    }

    /// `peerLinkFailureKind`.
    pub fn kind(&self) -> &'static str {
        match self.reason {
            _ if self.answered_as.is_some() => "wrong_environment",
            "unreachable" | "not_a_t3_environment" => "unreachable",
            "pairing_rejected" => "code_refused",
            _ => "other",
        }
    }
}

/// `PeerLinkCreateInput`.
#[derive(Clone, Debug, Default)]
pub struct LinkInput {
    /// `url`, then `alternateUrls`.
    pub urls: Vec<String>,
    pub pairing_code: String,
    pub access: String,
    pub expected_environment_id: Option<String>,
    pub expected_label: Option<String>,
}

/// `ResolvedPeerLink`: an address that answered as the peer, and the token to send there.
#[derive(Clone)]
pub struct Resolved {
    pub link: Link,
    pub url: String,
    pub token: String,
    pub capabilities: Value,
}

struct StoredLink {
    secret_name: String,
    link: Link,
}

fn read_row(row: &Row<'_>) -> rusqlite::Result<StoredLink> {
    let urls: String = row.get("urls_json")?;
    let time = |name: &str| -> rusqlite::Result<Option<i64>> {
        Ok(row
            .get::<_, Option<String>>(name)?
            .and_then(|text| time::parse_iso(&text)))
    };
    let linked_at = time("linked_at")?.unwrap_or_default();
    // A token from before link fencing carries work the peer would not fence, so like an
    // expired link only a new pairing code brings it back.
    let fenced = row.get::<_, i64>("fenced")? == 1;
    Ok(StoredLink {
        secret_name: row.get("secret_name")?,
        link: Link {
            environment_id: row.get("environment_id")?,
            label: row.get("label")?,
            urls: serde_json::from_str(&urls).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
            access: row.get("access")?,
            linked_at,
            expires_at: if fenced {
                time("expires_at")?.unwrap_or_default()
            } else {
                linked_at
            },
            last_reached_at: time("last_reached_at")?,
            last_error: row.get("last_error")?,
        },
    })
}

async fn stored(
    state: &SharedState,
    environment_id: &str,
) -> Result<Option<StoredLink>, LinkError> {
    let id = environment_id.to_owned();
    state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT * FROM peer_environment_links WHERE environment_id = ?1",
                    [id],
                    read_row,
                )
                .optional()
        })
        .await
        .map_err(LinkError::storage)
}

async fn all(state: &SharedState) -> Result<Vec<Link>, LinkError> {
    state
        .read(|connection| {
            connection
                .prepare("SELECT * FROM peer_environment_links ORDER BY label, environment_id")?
                .query_map([], |row| Ok(read_row(row)?.link))?
                .collect()
        })
        .await
        .map_err(LinkError::storage)
}

fn secrets(state: &SharedState) -> SecretStore {
    SecretStore::new(state.config.secrets_dir())
}

/// Requests to a peer. No redirect is followed: one could carry a pairing code or token to an
/// address nobody checked.
pub fn http() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::http_client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("http client")
    })
}

/// `probeTimeout`: a remote machine that is waking up takes longer than this one.
pub fn probe_timeout(origin: &str) -> Duration {
    let local = url::Url::parse(origin)
        .ok()
        .and_then(|url| url.host_str().map(hosts::is_loopback))
        .unwrap_or(false);
    Duration::from_secs(if local { 3 } else { 10 })
}

/// `peerOrigin`: the address's origin. Credentials travel there, so plain http is accepted only
/// where the network already encrypts.
fn peer_origin(address: &str) -> Result<String, LinkError> {
    let parsed = url::Url::parse(address)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"));
    // Never the address as given: it may hold a username, password or query.
    let Some((url, host)) = parsed
        .as_ref()
        .and_then(|url| url.host_str().map(|host| (url, host)))
    else {
        return Err(LinkError::new(
            "unreachable",
            "That address is not an http or https address.",
        ));
    };
    let origin = url.origin().ascii_serialization();
    if url.scheme() == "http" && !hosts::is_loopback(host) && !hosts::is_tailnet(host) {
        return Err(LinkError::new(
            "unreachable",
            format!(
                "{origin} is plain http, which would send the link's credentials unencrypted. Use its https address, or its Tailscale address."
            ),
        ));
    }
    Ok(origin)
}

/// The fields of `ExecutionEnvironmentDescriptor` this version cannot do without.
fn decode_descriptor(mut descriptor: Value) -> Option<Value> {
    for key in ["environmentId", "label", "serverVersion"] {
        let text = descriptor.get(key)?.as_str()?.trim();
        if text.is_empty() {
            return None;
        }
        let text = json!(text);
        descriptor[key] = text;
    }
    let platform = &descriptor["platform"];
    let known = matches!(
        platform["os"].as_str()?,
        "darwin" | "linux" | "windows" | "unknown"
    ) && matches!(platform["arch"].as_str()?, "arm64" | "x64" | "other");
    (known && descriptor["capabilities"].is_object()).then_some(descriptor)
}

enum ProbeError {
    Transport(Option<&'static str>),
    NotT3,
}

fn certificate_code(code: &str) -> bool {
    [
        "CERT",
        "SELF_SIGNED",
        "UNABLE_TO_GET",
        "UNABLE_TO_VERIFY",
        "INVALID_CA",
        "INVALID_PURPOSE",
        "PATH_LENGTH_EXCEEDED",
        "HOSTNAME_MISMATCH",
    ]
    .iter()
    .any(|part| code.contains(part))
}

async fn descriptor_at(origin: &str) -> Result<Value, ProbeError> {
    let response = http()
        .get(format!("{origin}/.well-known/t3/environment"))
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|error| {
            ProbeError::Transport(crate::host::usage_sources::cliproxy::node_error_code(
                &error,
            ))
        })?;
    if response.status() != 200 {
        return Err(ProbeError::NotT3);
    }
    let body = response
        .json::<Value>()
        .await
        .map_err(|_| ProbeError::NotT3)?;
    decode_descriptor(body).ok_or(ProbeError::NotT3)
}

/// The environment answering at `origin`, or why nothing there answers as T3 Code. One retry
/// keeps a brief network drop from listing a live peer as down.
async fn probe(origin: &str) -> Result<Value, LinkError> {
    let timeout = probe_timeout(origin);
    let answer = tokio::time::timeout(timeout, async {
        match descriptor_at(origin).await {
            Err(ProbeError::Transport(Some(code))) if certificate_code(code) => {
                Err(ProbeError::Transport(Some(code)))
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
                descriptor_at(origin).await
            }
            found => found,
        }
    })
    .await;
    let unreachable = |message: String| Err(LinkError::new("unreachable", message));
    match answer {
        Ok(Ok(descriptor)) => Ok(descriptor),
        Err(_) => unreachable(format!(
            "{origin} did not answer within {} seconds.",
            timeout.as_secs()
        )),
        Ok(Err(ProbeError::Transport(Some(code)))) if certificate_code(code) => unreachable(
            format!("{origin} presented a certificate this machine rejected ({code})."),
        ),
        Ok(Err(ProbeError::Transport(Some(code)))) => {
            unreachable(format!("{origin} did not answer ({code})."))
        }
        Ok(Err(ProbeError::Transport(None))) => unreachable(format!("{origin} did not answer.")),
        Ok(Err(ProbeError::NotT3)) => Err(LinkError::new(
            "not_a_t3_environment",
            format!(
                "{origin} answered, but not as a T3 Code environment this version understands."
            ),
        )),
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// The first of `urls` to answer as `environment_id`; the addresses race, so a silent one never
/// delays one that answers.
async fn first_answering(urls: &[String], environment_id: &str) -> Option<(String, Value)> {
    let mut probes = tokio::task::JoinSet::new();
    for url in urls {
        let (url, id) = (url.clone(), environment_id.to_owned());
        probes.spawn(async move {
            let peer = probe(&url).await.ok()?;
            (text(&peer, "environmentId") == id).then_some((url, peer))
        });
    }
    while let Some(probed) = probes.join_next().await {
        if let Ok(Some(found)) = probed {
            return Some(found);
        }
    }
    None
}

/// Whether a peer holds a linked agent to its limits and keeps its work within its link.
fn limits_hold(peer: &Value) -> bool {
    peer["capabilities"]["mcpModeLimitHeader"] == true && peer["capabilities"]["linkFence"] == true
}

fn random_text(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).expect("system randomness");
    URL_SAFE_NO_PAD.encode(buffer)
}

struct Issued {
    access_token: String,
    expires_in: f64,
}

/// One sign-in request: the 200 body, or the refusal's text under `refusal_key` in a 400 body.
async fn sign_in_step(
    origin: &str,
    request: reqwest::RequestBuilder,
    refusal_key: &str,
) -> Result<Result<Value, String>, LinkError> {
    let stopped = |cause: &str| LinkError {
        cause: Some(Box::new(crate::workspace::wire::tagged_defect(
            "HttpClientError",
            cause,
            None,
        ))),
        ..LinkError::new(
            "unreachable",
            format!("{origin} stopped answering while linking."),
        )
    };
    let response = request
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|error| stopped(&format!("Transport error ({})", error.without_url())))?;
    let status = response.status().as_u16();
    // Registering answers 201.
    let accepted = matches!(status, 200 | 201);
    if !accepted && status != 400 {
        return Err(stopped(&format!("StatusCode error ({status})")));
    }
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    if accepted {
        return Ok(Ok(body));
    }
    match body.get(refusal_key).and_then(Value::as_str) {
        Some(refusal) => Ok(Err(refusal.to_owned())),
        None => Err(unreadable(origin)),
    }
}

fn unreadable(origin: &str) -> LinkError {
    LinkError::new(
        "incompatible",
        format!(
            "{origin} answered in a shape this version does not understand. Update both environments."
        ),
    )
}

/// Signs in to the peer's `/mcp` with a pairing code: register, decide, exchange.
async fn sign_in(origin: &str, input: &LinkInput, client_name: &str) -> Result<Issued, LinkError> {
    let rejected = |message: String| LinkError::new("pairing_rejected", message);
    let registered = sign_in_step(
        origin,
        http()
            .post(format!("{origin}/oauth/mcp/register"))
            .json(&json!({
                "client_name": client_name,
                "redirect_uris": [REDIRECT_URI],
                "software_id": SOFTWARE_ID,
            })),
        "error_description",
    )
    .await?
    .map_err(|refusal| {
        rejected(format!(
            "The peer refused to register this environment: {refusal}"
        ))
    })?;
    let client_id = registered["client_id"]
        .as_str()
        .ok_or_else(|| unreadable(origin))?;
    let verifier = random_text(32);
    let state = random_text(16);
    let resource = format!("{origin}/mcp");
    let decided = sign_in_step(
        origin,
        http()
            .post(format!("{origin}/oauth/mcp/decision"))
            .json(&json!({
                "authorization": {
                    "response_type": "code",
                    "client_id": client_id,
                    "redirect_uri": REDIRECT_URI,
                    "code_challenge": URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier)),
                    "code_challenge_method": "S256",
                    "state": state,
                    "resource": resource,
                },
                "decision": {
                    "_tag": "pairing-code",
                    "access": input.access,
                    "code": input.pairing_code,
                },
            })),
        "message",
    )
    .await?
    .map_err(rejected)?;
    let redirect = decided["redirectTo"]
        .as_str()
        .ok_or_else(|| unreadable(origin))?;
    let Ok(redirect) = url::Url::parse(redirect) else {
        return Err(LinkError::new(
            "incompatible",
            format!(
                "{origin} answered the sign-in with an address this version cannot read. Update both environments."
            ),
        ));
    };
    let parameter = |name: &str| {
        redirect
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    let code = parameter("code").filter(|_| parameter("state").as_deref() == Some(&state));
    let Some(code) = code else {
        return Err(rejected(parameter("error_description").unwrap_or_else(
            || "The peer did not approve the link. Check the pairing code and try again.".into(),
        )));
    };
    let issued = sign_in_step(
        origin,
        http().post(format!("{origin}/oauth/mcp/token")).form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT_URI),
            ("client_id", client_id),
            ("code_verifier", &verifier),
            ("resource", &resource),
        ]),
        "error_description",
    )
    .await?
    .map_err(|refusal| rejected(format!("The peer refused the sign-in: {refusal}")))?;
    match (&issued["access_token"], &issued["expires_in"]) {
        (Value::String(token), Value::Number(seconds)) if issued["token_type"] == "Bearer" => {
            Ok(Issued {
                access_token: token.clone(),
                expires_in: seconds.as_f64().unwrap_or_default(),
            })
        }
        _ => Err(unreadable(origin)),
    }
}

/// Where the peer answered: the address to sign in at, what it said, and every address to keep.
struct Answering {
    primary: String,
    peer: Value,
    origins: Vec<String>,
}

/// `answeringAs`: the addresses that answer as `environment_id`. When none does, the failure
/// says why for each.
async fn answering_as(
    urls: &[String],
    environment_id: &str,
    name: &str,
) -> Result<Answering, LinkError> {
    let checks = urls.iter().map(|url| async move {
        let origin = peer_origin(url)?;
        // Loopback is this machine, where anything may answer as the one picked.
        let own = url::Url::parse(&origin)
            .ok()
            .and_then(|url| url.host_str().map(hosts::is_loopback))
            .unwrap_or(false);
        if own {
            return Err(LinkError::new(
                "unreachable",
                format!("{origin} is this machine, not {name}."),
            ));
        }
        let peer = probe(&origin).await?;
        if text(&peer, "environmentId") != environment_id {
            let label = text(&peer, "label").to_owned();
            return Err(LinkError {
                answered_as: Some(label.clone()),
                ..LinkError::new(
                    "unreachable",
                    format!("{origin} answered as another environment, {label}."),
                )
            });
        }
        Ok((origin, peer))
    });
    let mut matching = Vec::new();
    let mut failures = Vec::new();
    for checked in futures_util::future::join_all(checks).await {
        match checked {
            Ok(found) => matching.push(found),
            Err(failure) => failures.push(failure),
        }
    }
    let Some((primary, peer)) = matching.first().cloned() else {
        let why: Vec<&str> = failures.iter().map(|f| f.message.as_str()).collect();
        return Err(LinkError {
            answered_as: failures.iter().find_map(|f| f.answered_as.clone()),
            ..LinkError::new(
                "unreachable",
                format!("This environment could not reach {name}: {}", why.join(" ")),
            )
        });
    };
    let mut origins: Vec<String> = Vec::new();
    for (origin, _) in matching {
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    Ok(Answering {
        primary,
        peer,
        origins,
    })
}

/// `answeringAt`: the peer at the first address, with every address checked for credentials.
async fn answering_at(urls: &[String]) -> Result<Answering, LinkError> {
    let origins = urls
        .iter()
        .map(|url| peer_origin(url))
        .collect::<Result<Vec<_>, _>>()?;
    let primary = origins[0].clone();
    let peer = probe(&primary).await?;
    Ok(Answering {
        primary,
        peer,
        origins,
    })
}

/// `link`, or with `keep_linked` `linkUnlessLinked`: a machine whose link has not expired is left
/// as it is, its pairing code unused. The flag says whether it was linked already.
pub async fn link(
    state: &SharedState,
    input: &LinkInput,
    keep_linked: bool,
) -> Result<(Link, bool), LinkError> {
    if let Some(disabled) = links_disabled() {
        return Err(LinkError::new("disabled", disabled));
    }
    let Answering {
        primary,
        peer,
        origins,
    } = match &input.expected_environment_id {
        None => answering_at(&input.urls).await?,
        Some(id) => {
            answering_as(
                &input.urls,
                id,
                input.expected_label.as_deref().unwrap_or(id),
            )
            .await?
        }
    };
    let (peer_id, peer_label) = (text(&peer, "environmentId"), text(&peer, "label"));
    let current = stored(state, peer_id)
        .await?
        .map(|row| row.link)
        .filter(|link| !link.expired());
    if let Some(current) = current {
        if keep_linked {
            return Ok((current, true));
        }
        // Anything can answer as a linked machine, so an address alone renews its link only where
        // the link already reaches it, and never moves it.
        if input.expected_environment_id.is_none() && !current.urls.contains(&primary) {
            let label = &current.label;
            return Err(LinkError::new(
                "pairing_rejected",
                format!(
                    "{primary} answers as {label}, which is already linked at another address. If {label} moved, forget that link first."
                ),
            ));
        }
    }
    if peer_id == state.environment_id {
        return Err(LinkError::new("self", "That address is this environment."));
    }
    if !limits_hold(&peer) {
        return Err(outdated(peer_label));
    }
    let own = state.descriptor();
    let own_label = text(&own, "label");
    let issued = sign_in(&primary, input, &format!("{CLIENT_NAME_PREFIX}{own_label}")).await?;
    let now = time::now_ms();
    let linked = Link {
        environment_id: peer_id.to_owned(),
        label: peer_label.to_owned(),
        urls: origins,
        access: input.access.clone(),
        linked_at: now,
        expires_at: now + (issued.expires_in * 1000.0) as i64,
        last_reached_at: Some(now),
        last_error: None,
    };
    // The token goes under a name of its own before the row points at it, so the row and its
    // token are replaced together.
    let mut name = [0u8; 16];
    getrandom::fill(&mut name).expect("system randomness");
    let secret_name = format!("peer-link-{}", crate::host::assets::store::hex(&name));
    let store = secrets(state);
    store
        .set(&secret_name, issued.access_token.as_bytes())
        .map_err(LinkError::storage)?;
    let saved = state
        .write({
            let (link, secret_name) = (linked.clone(), secret_name.clone());
            move |connection| {
                let previous: Option<String> = connection
                    .query_row(
                        "SELECT secret_name FROM peer_environment_links WHERE environment_id = ?1",
                        [&link.environment_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                connection.execute(
                    "INSERT INTO peer_environment_links (environment_id, secret_name, label,
                       urls_json, access, linked_at, expires_at, last_reached_at, last_error, fenced)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?6, NULL, 1)
                     ON CONFLICT (environment_id) DO UPDATE SET
                       secret_name = excluded.secret_name, fenced = excluded.fenced,
                       label = excluded.label, urls_json = excluded.urls_json,
                       access = excluded.access, linked_at = excluded.linked_at,
                       expires_at = excluded.expires_at,
                       last_reached_at = excluded.last_reached_at, last_error = NULL",
                    params![
                        link.environment_id,
                        secret_name,
                        link.label,
                        json!(link.urls).to_string(),
                        link.access,
                        time::format_iso(link.linked_at),
                        time::format_iso(link.expires_at),
                    ],
                )?;
                Ok(previous)
            }
        })
        .await;
    match saved {
        Err(error) => {
            // A token no row names could never be removed.
            let _ = store.remove(&secret_name);
            Err(LinkError::storage(error))
        }
        Ok(previous) => {
            if let Some(previous) = previous.filter(|previous| *previous != secret_name) {
                let _ = store.remove(&previous);
            }
            Ok((linked, false))
        }
    }
}

fn expired(label: &str) -> LinkError {
    LinkError::new(
        "expired",
        format!("The link to {label} expired. Link it again with a new pairing code from {label}."),
    )
}

fn outdated(label: &str) -> LinkError {
    LinkError::new(
        "incompatible",
        format!(
            "{label} runs a T3 Code version that cannot keep a linked agent's limits. Update it, then link again."
        ),
    )
}

/// A peer's label follows its machine name, so the link takes the one its address answers with.
async fn with_label(state: &SharedState, mut link: Link, label: &str) -> Link {
    if label != link.label {
        label.clone_into(&mut link.label);
        let (id, label) = (link.environment_id.clone(), label.to_owned());
        log_failure(
            state
                .write(move |connection| {
                    connection.execute(
                        "UPDATE peer_environment_links SET label = ?1 WHERE environment_id = ?2",
                        [label, id],
                    )
                })
                .await,
        );
    }
    link
}

fn log_failure<T>(result: rusqlite::Result<T>) {
    if let Err(error) = result {
        eprintln!("peer: could not update a link: {error}");
    }
}

/// `list`: every link with whether it can be used now, asking each peer at once.
pub async fn list(state: &SharedState) -> Result<Vec<Value>, LinkError> {
    let links = all(state).await?;
    if let Some(disabled) = links_disabled() {
        return Ok(links
            .into_iter()
            .map(|mut link| {
                link.last_error = Some(disabled.to_owned());
                link.summary(if link.expired() {
                    "expired"
                } else {
                    "unreachable"
                })
            })
            .collect());
    }
    Ok(
        futures_util::future::join_all(links.into_iter().map(|link| async move {
            if link.expired() {
                return link.summary("expired");
            }
            let answered = tokio::time::timeout(
                LIST_PROBE_TIMEOUT,
                first_answering(&link.urls, &link.environment_id),
            )
            .await
            .ok()
            .flatten();
            match answered {
                None => link.summary("unreachable"),
                Some((_, peer)) => with_label(state, link, text(&peer, "label"))
                    .await
                    .summary("reachable"),
            }
        }))
        .await,
    )
}

/// `names`: the unexpired links' names, from what is stored.
pub async fn names(state: &SharedState) -> Result<Vec<(String, String)>, LinkError> {
    Ok(all(state)
        .await?
        .into_iter()
        .filter(|link| !link.expired())
        .map(|link| (link.environment_id, link.label))
        .collect())
}

/// The stored link, without asking the peer whether it answers.
pub async fn get(state: &SharedState, environment_id: &str) -> Result<Option<Link>, LinkError> {
    Ok(stored(state, environment_id).await?.map(|row| row.link))
}

/// `unlink`: forgets the link here, then asks the peer to end its session. `(removed,
/// endedThere)`.
pub async fn unlink(state: &SharedState, environment_id: &str) -> Result<(bool, bool), LinkError> {
    let id = environment_id.to_owned();
    let deleted: Option<(String, String)> = state
        .write(move |connection| {
            connection
                .query_row(
                    "DELETE FROM peer_environment_links WHERE environment_id = ?1
                     RETURNING secret_name, urls_json",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
        })
        .await
        .map_err(LinkError::storage)?;
    let Some((secret_name, urls)) = deleted else {
        return Ok((false, false));
    };
    let store = secrets(state);
    // An unreadable token only skips the revocation; the secret is still removed.
    let token = store.get(&secret_name).unwrap_or_else(|error| {
        eprintln!("peer: could not read the unlinked peer's token: {error}");
        None
    });
    store.remove(&secret_name).map_err(LinkError::storage)?;
    let ended = match token {
        Some(token) => {
            revoke_at_peer(environment_id, &urls, &String::from_utf8_lossy(&token)).await
        }
        None => false,
    };
    Ok((true, ended))
}

/// Best effort: a peer that is gone or too old to revoke lets its session expire instead. The
/// token goes only to an address that still answers as the peer.
async fn revoke_at_peer(environment_id: &str, urls: &str, token: &str) -> bool {
    let urls: Vec<String> = serde_json::from_str(urls).unwrap_or_default();
    let mut asked = tokio::task::JoinSet::new();
    for url in urls {
        let (id, token) = (environment_id.to_owned(), token.to_owned());
        asked.spawn(async move {
            let Ok(peer) = probe(&url).await else {
                return false;
            };
            text(&peer, "environmentId") == id
                && http()
                    .post(format!("{url}/oauth/mcp/revoke"))
                    .form(&[("token", token)])
                    .timeout(probe_timeout(&url))
                    .send()
                    .await
                    .is_ok_and(|response| response.status().is_success())
        });
    }
    while let Some(ended) = asked.join_next().await {
        if matches!(ended, Ok(true)) {
            return true;
        }
    }
    false
}

/// `resolve`: an address that answers as the linked peer, with its token, ready to call.
pub async fn resolve(state: &SharedState, environment_id: &str) -> Result<Resolved, LinkError> {
    if let Some(disabled) = links_disabled() {
        return Err(LinkError::new("disabled", disabled));
    }
    let not_linked = || {
        LinkError::new(
            "unknown_link",
            format!(
                "This environment is not linked to {environment_id}. t3_environment_links lists the linked ones."
            ),
        )
    };
    let store = secrets(state);
    let mut row = stored(state, environment_id)
        .await?
        .ok_or_else(not_linked)?;
    let mut token = None;
    for _ in 0..2 {
        if row.link.expired() {
            return Err(expired(&row.link.label));
        }
        token = store.get(&row.secret_name).map_err(LinkError::storage)?;
        if token.is_some() {
            break;
        }
        // An unlink removes the row before its secret; a renewal renames the secret.
        let latest = stored(state, environment_id)
            .await?
            .ok_or_else(not_linked)?;
        if latest.secret_name == row.secret_name {
            break;
        }
        row = latest;
    }
    let link = row.link;
    let Some(token) = token else {
        return Err(LinkError::new(
            "unknown_link",
            format!(
                "The link to {} lost its credential. Link it again.",
                link.label
            ),
        ));
    };
    let Some((url, peer)) = first_answering(&link.urls, environment_id).await else {
        return Err(LinkError::new(
            "unreachable",
            format!("{} did not answer at {}.", link.label, link.urls.join(", ")),
        ));
    };
    if !limits_hold(&peer) {
        return Err(outdated(&link.label));
    }
    Ok(Resolved {
        link: with_label(state, link, text(&peer, "label")).await,
        url,
        token: String::from_utf8_lossy(&token).into_owned(),
        capabilities: peer["capabilities"].clone(),
    })
}

/// Records the outcome of a call, so listing shows whether the peer answered last time.
pub async fn record_outcome(state: &SharedState, environment_id: &str, error: Option<String>) {
    let id = environment_id.to_owned();
    log_failure(
        state
            .write(move |connection| match error {
                None => connection.execute(
                    "UPDATE peer_environment_links SET last_reached_at = ?1, last_error = NULL
                     WHERE environment_id = ?2",
                    [time::now_iso(), id],
                ),
                Some(error) => connection.execute(
                    "UPDATE peer_environment_links SET last_error = ?1 WHERE environment_id = ?2",
                    [error, id],
                ),
            })
            .await,
    );
}

/// Records a later end the peer gives the link's session: using a link renews it there.
pub async fn record_expiry(state: &SharedState, environment_id: &str, expires_at: i64) {
    let (id, at) = (environment_id.to_owned(), time::format_iso(expires_at));
    log_failure(
        state
            .write(move |connection| {
                connection.execute(
                    "UPDATE peer_environment_links SET expires_at = ?1
                     WHERE environment_id = ?2 AND expires_at < ?1",
                    [at, id],
                )
            })
            .await,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_go_only_where_the_network_encrypts() {
        for (address, origin) in [
            ("https://box.example/path?q=1", "https://box.example"),
            ("http://localhost:3773/x", "http://localhost:3773"),
            ("http://127.0.0.2:3773", "http://127.0.0.2:3773"),
            ("http://[::1]:3773", "http://[::1]:3773"),
            ("http://mac.tail1.ts.net", "http://mac.tail1.ts.net"),
            ("http://[fd7a:115c:a1e0::5]", "http://[fd7a:115c:a1e0::5]"),
        ] {
            assert_eq!(peer_origin(address).unwrap(), origin);
        }
        for address in [
            "http://192.168.1.4:3773",
            "http://100.70.0.1",
            "http://127.example.com",
            "ftp://localhost",
            "http://user:pw@",
            "nothing",
        ] {
            let error = peer_origin(address).unwrap_err();
            assert_eq!(error.reason, "unreachable");
            assert!(!error.message.contains("pw"));
        }
    }
}
