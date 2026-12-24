//! Linking this environment to T3 Connect and answering the relay (`cloud/CloudLink.ts`).

use std::time::Duration;

use reqwest::Method;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::config::{
    self, CONFIRMED_ORIGIN, ENVIRONMENT_CREDENTIAL, HOLD_WEBHOOKS, LINK_REVOKED, LINKED_USER_ID,
    LinkMode, MINT_PUBLIC_KEY, Origin, PUBLISH_AGENT_ACTIVITY, RELAY_ISSUER, RELAY_URL,
    RUNTIME_CONFIG, RuntimeConfig, text,
};
use super::host_request::{self, Host, HostRequest};
use super::jwt::{self, normalize_issuer};
use super::relay::{self, Rejection, RelayError};
use super::runtime::RuntimeStatus;
use super::{Connect, ConnectError, ok_response, public_config, sleep_jitter};
use crate::mcp::tools::threads::uri_component;
use crate::{SharedState, time};

const ENDPOINT_ORIGIN_INVALID: &str = "Invalid managed endpoint origin.";
const LOCAL_ORIGIN_INVALID: &str = "Could not resolve local environment origin.";
const NOT_LINKED: &str = "Link this environment to T3 Connect first.";
const ACCOUNT_MISMATCH: &str = "This environment is already linked to a different cloud account. Unlink it before switching accounts.";
const SUPERSEDED: &str = "The managed tunnel configuration changed during registration.";
const RUNTIME_NOT_STARTED: &str = "Managed endpoint runtime could not be started.";
const ORIGIN_UNCONFIRMED: &str = "Managed endpoint origin could not be confirmed.";
const PERSIST_CONFIG: &str = "Could not persist environment relay configuration.";
const PERSIST_DESIRED_LINK: &str = "Could not persist desired T3 Connect link state.";
const READ_PREFERENCES: &str = "Could not read environment cloud preferences.";
const PERSIST_PREFERENCES: &str = "Could not persist environment cloud preferences.";
const UPDATE_LIVE_ACTIVITY: &str = "Could not update T3 Connect Live Activity preferences.";
const MAX_PROOF_LIFETIME_S: i64 = 5 * 60;
const CLOCK_SKEW_S: i64 = 60;
const ACTIVATION_RETRY_MAX: Duration = Duration::from_secs(30);

/// `RelayLinkProofRequest`; its origin is only decoded, as the proof names this server's own.
pub struct LinkProofRequest {
    pub challenge: String,
    pub relay_issuer: String,
    pub endpoint: Value,
}

impl LinkProofRequest {
    pub fn decode(body: &Value) -> Option<Self> {
        let endpoint = &body["endpoint"];
        Origin::decode(body.get("origin")?)?;
        Some(Self {
            challenge: body["challenge"].as_str()?.to_owned(),
            relay_issuer: body["relayIssuer"].as_str()?.to_owned(),
            endpoint: json!({
                "httpBaseUrl": text(&endpoint["httpBaseUrl"])?,
                "wsBaseUrl": text(&endpoint["wsBaseUrl"])?,
                "providerKind": config::provider_kind(&endpoint["providerKind"])?,
            }),
        })
    }
}

/// `RelayEnvironmentConfigRequest`: a link as it is stored. It holds credentials, so no `Debug`.
pub struct RelayConfig {
    relay_url: String,
    relay_issuer: Option<String>,
    cloud_user_id: String,
    environment_credential: String,
    cloud_mint_public_key: String,
    endpoint_runtime: Option<RuntimeConfig>,
}

fn nullable_runtime(value: &Value) -> Option<Option<RuntimeConfig>> {
    match value {
        Value::Null => Some(None),
        config => RuntimeConfig::decode(config).map(Some),
    }
}

impl RelayConfig {
    pub fn decode(body: &Value) -> Option<Self> {
        let plain = |name: &str| body[name].as_str().map(str::to_owned);
        Some(Self {
            relay_url: plain("relayUrl")?,
            relay_issuer: match body.get("relayIssuer") {
                None => None,
                Some(issuer) => Some(issuer.as_str()?.to_owned()),
            },
            cloud_user_id: plain("cloudUserId")?,
            environment_credential: plain("environmentCredential")?,
            cloud_mint_public_key: plain("cloudMintPublicKey")?,
            endpoint_runtime: nullable_runtime(body.get("endpointRuntime")?)?,
        })
    }

    /// The link a relay answered with (`RelayEnvironmentLinkResponse`).
    fn from_link(relay_url: &str, link: &Value) -> Option<Self> {
        link["ok"].as_bool()?;
        text(&link["environmentId"])?;
        decode_endpoint(&link["endpoint"])?;
        Some(Self {
            relay_url: relay_url.to_owned(),
            relay_issuer: Some(text(&link["relayIssuer"])?),
            cloud_user_id: text(&link["cloudUserId"])?,
            environment_credential: text(&link["environmentCredential"])?,
            cloud_mint_public_key: text(&link["cloudMintPublicKey"])?,
            endpoint_runtime: nullable_runtime(link.get("endpointRuntime")?)?,
        })
    }

    fn validate(&self) -> Result<(), ConnectError> {
        let secure = |url: &str| public_config::secure_relay_origin(url).is_some();
        let blank = |text: &str| crate::mcp_oauth::js_trim(text).is_empty();
        let problem = if !secure(&self.relay_url) {
            "Relay URL must be a secure absolute HTTPS URL."
        } else if self.relay_issuer.as_deref().is_some_and(|it| !secure(it)) {
            "Relay issuer must be a secure absolute HTTPS URL."
        } else if blank(&self.environment_credential) {
            "Relay environment credential is required."
        } else if blank(&self.cloud_user_id) {
            "Cloud user id is required."
        } else if jwt::public_key(&self.cloud_mint_public_key).is_none() {
            "Cloud mint public key must be a valid Ed25519 public key."
        } else {
            return Ok(());
        };
        Err(ConnectError::BadRequest(problem))
    }
}

fn decode_endpoint(endpoint: &Value) -> Option<()> {
    text(&endpoint["httpBaseUrl"])?;
    text(&endpoint["wsBaseUrl"])?;
    config::provider_kind(&endpoint["providerKind"]).map(|_| ())
}

/// How a server takes on a link.
#[derive(Default)]
struct Install<'a> {
    /// The relay says the tunnel leads to this origin, so it may start.
    confirmed_origin: Option<&'a Origin>,
    /// Only an explicit link replaces a revoked one: a wrong clock can mark a live link revoked.
    replace_revoked: bool,
}

/// `ManagedTunnelRegistration`.
pub enum Registration {
    NotLinked,
    Superseded,
    Revoked,
    RecoveryRequired(RuntimeConfig),
    Ready(RuntimeStatus),
}

/// What of a stored managed link the relay calls need.
struct ManagedLink {
    config_json: String,
    relay_url: String,
    cloud_user_id: String,
    credential: String,
}

fn unavailable(status: RuntimeStatus) -> ConnectError {
    ConnectError::Unavailable {
        message: RUNTIME_NOT_STARTED,
        status,
    }
}

fn applied(status: &RuntimeStatus) -> Value {
    json!({"ok": true, "endpointRuntimeStatus": status.encode()})
}

fn rollback_failed(error: &dyn std::fmt::Display) {
    eprintln!("Could not roll back a T3 Connect preference: {error}");
}

/// The relay request that a proof answers.
#[derive(Clone, Copy)]
enum Signed {
    Health,
    Mint,
}

impl Signed {
    fn rejected(self) -> ConnectError {
        ConnectError::Unauthorized(match self {
            Self::Health => "Invalid cloud health request.",
            Self::Mint => "Invalid cloud mint request.",
        })
    }

    fn replayed(self) -> ConnectError {
        ConnectError::Conflict(match self {
            Self::Health => "Cloud health request was already consumed.",
            Self::Mint => "Cloud mint request was already consumed.",
        })
    }
}

/// A relay's signed request, once it has been verified and spent.
struct Verified {
    claims: Map<String, Value>,
    issuer: String,
    nonce: String,
    now_ms: i64,
}

impl Connect {
    /// `serverLoopbackOrigin`: the tunnel has to reach this server, so a proof names its own
    /// address, never one the caller chose.
    fn loopback(&self) -> Result<&Origin, ConnectError> {
        if matches!(&*self.origin.host, "127.0.0.1" | "[::1]") {
            Ok(&self.origin)
        } else {
            Err(ConnectError::BadRequest(LOCAL_ORIGIN_INVALID))
        }
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// `linkProof`: what the relay asks for before it links this environment.
    pub fn link_proof(
        &self,
        state: &SharedState,
        request: &LinkProofRequest,
    ) -> Result<String, ConnectError> {
        self.check_allowed()?;
        self.make_link_proof(state, request)
            .map_err(|error| error.during("Could not generate environment link proof."))
    }

    fn make_link_proof(
        &self,
        state: &SharedState,
        request: &LinkProofRequest,
    ) -> Result<String, ConnectError> {
        let scopes = match request.endpoint["providerKind"].as_str() {
            Some(config::CLOUDFLARE_TUNNEL) => {
                json!(["agent_activity_notifications", "managed_tunnels"])
            }
            Some("manual") => json!(["agent_activity_notifications"]),
            _ => return Err(ConnectError::BadRequest(ENDPOINT_ORIGIN_INVALID)),
        };
        let origin = self.loopback()?;
        // Only the relay's clock is borrowed; the relay still verifies and spends the challenge.
        let issued_at = jwt::decode_unverified(&request.challenge)
            .and_then(|claims| claims.get("iat")?.as_f64())
            .filter(|iat| iat.fract() == 0.0 && *iat > 0.0 && *iat <= 9_007_199_254_740_991.0)
            .map_or_else(|| time::now_ms().div_euclid(1000), |iat| iat as i64);
        let key = self.key()?;
        let environment = &state.environment_id;
        let claims = json!({
            "iss": format!("t3-env:{environment}"),
            "aud": normalize_issuer(&request.relay_issuer),
            "sub": environment,
            "jti": Uuid::new_v4().to_string(),
            "iat": issued_at,
            "exp": issued_at + MAX_PROOF_LIFETIME_S,
            "challenge": request.challenge,
            "descriptor": state.descriptor(),
            "environmentId": environment,
            "environmentPublicKey": key.public_pem.trim(),
            "endpoint": request.endpoint,
            "origin": origin.encode(),
            "scopes": scopes,
        });
        key.sign(jwt::LINK_PROOF, &claims)
            .ok_or(ConnectError::internal("Failed to sign cloud link JWT."))
    }

    /// `applyCloudRelayConfig`: replaces the stored link. The caller holds the link lock.
    async fn install(
        &self,
        link: &RelayConfig,
        options: Install<'_>,
    ) -> Result<Value, ConnectError> {
        link.validate()?;
        // An unsupported tunnel is refused before it can stop a healthy one.
        if let Some(runtime) = link.endpoint_runtime.as_ref().filter(|it| !it.is_tunnel()) {
            return Err(unavailable(RuntimeStatus::Unsupported {
                provider_kind: runtime.provider_kind.clone(),
            }));
        }
        let secrets = &self.secrets;
        if options.replace_revoked {
            let revoked = secrets.get(LINK_REVOKED)?.is_some();
            let previous = secrets.text(LINKED_USER_ID)?;
            // The command line's sign-in may belong to the old account. It is let go before the
            // link, so a failed write leaves the mark for another try.
            if revoked && previous.as_ref() != Some(&link.cloud_user_id) {
                config::set_desired_link(secrets, None)?;
            }
            config::drop_revoked_link(secrets)?;
        }
        match secrets.text(LINKED_USER_ID) {
            Ok(None) => {}
            Ok(Some(linked)) if linked == link.cloud_user_id => {}
            Ok(Some(_)) => return Err(ConnectError::Conflict(ACCOUNT_MISMATCH)),
            Err(error) => {
                return Err(ConnectError::Secret(error)
                    .during("Could not verify the linked cloud account."));
            }
        }
        self.runtime.apply(None).await;
        secrets.remove(CONFIRMED_ORIGIN)?;
        secrets.remove(RUNTIME_CONFIG)?;
        secrets.set(RELAY_URL, link.relay_url.as_bytes())?;
        let issuer = link.relay_issuer.as_ref().unwrap_or(&link.relay_url);
        secrets.set(RELAY_ISSUER, issuer.as_bytes())?;
        secrets.set(
            ENVIRONMENT_CREDENTIAL,
            link.environment_credential.as_bytes(),
        )?;
        secrets.remove(LINK_REVOKED)?;
        secrets.set(MINT_PUBLIC_KEY, link.cloud_mint_public_key.as_bytes())?;
        if let Some(runtime) = &link.endpoint_runtime {
            secrets.set(RUNTIME_CONFIG, runtime.encode().to_string().as_bytes())?;
        }
        // The linked user goes last: it marks a complete link that a start can recover. After a
        // partial write the machine stays unlinked and can be linked again.
        secrets.set(LINKED_USER_ID, link.cloud_user_id.as_bytes())?;
        self.awareness.request_catch_up();
        let (Some(runtime), Some(origin)) = (&link.endpoint_runtime, options.confirmed_origin)
        else {
            return Ok(applied(&RuntimeStatus::Disabled));
        };
        let status = self.runtime.apply(Some(runtime)).await;
        if !status.is_running() {
            return Err(unavailable(status));
        }
        secrets.set(CONFIRMED_ORIGIN, &config::confirmed_origin(runtime, origin))?;
        Ok(applied(&status))
    }

    /// `applyRelayConfig`: a client linked this environment; stores the link and brings its tunnel
    /// up once the relay has confirmed where it leads.
    pub async fn apply_config(
        &self,
        state: &SharedState,
        link: &RelayConfig,
    ) -> Result<Value, ConnectError> {
        self.check_allowed()?;
        self.apply_and_register(state, link)
            .await
            .map_err(|error| error.during(PERSIST_CONFIG))
    }

    async fn apply_and_register(
        &self,
        state: &SharedState,
        link: &RelayConfig,
    ) -> Result<Value, ConnectError> {
        let result = {
            let _link = self.runtime.lock_link().await;
            let options = Install {
                replace_revoked: true,
                ..Install::default()
            };
            self.install(link, options).await?
        };
        if link.endpoint_runtime.is_none() {
            return Ok(result);
        }
        let mut retries = 2;
        let registration = loop {
            match self.register(state, false).await {
                Err(error)
                    if retries > 0 && error.is_retryable() && !error.is_unavailable_endpoint() =>
                {
                    retries -= 1;
                }
                other => break other?,
            }
        };
        match registration {
            Registration::Ready(status) => return Ok(applied(&status)),
            Registration::Superseded => return Err(ConnectError::Conflict(SUPERSEDED)),
            Registration::RecoveryRequired(config) => self.runtime.request_recovery(config),
            Registration::NotLinked | Registration::Revoked => {}
        }
        Err(ConnectError::Unavailable {
            message: ORIGIN_UNCONFIRMED,
            status: RuntimeStatus::Disabled,
        })
    }

    /// `startManagedTunnelIfOriginConfirmed`: starts the stored tunnel when the relay confirmed
    /// that it leads here. Another process can hold any other port.
    pub async fn start_if_confirmed(&self) -> Result<bool, ConnectError> {
        if !self.allowed {
            return Ok(false);
        }
        let _link = self.runtime.lock_link().await;
        let config = self.secrets.get(RUNTIME_CONFIG)?;
        let marker = self.secrets.get(CONFIRMED_ORIGIN)?;
        let config = config.and_then(|bytes| RuntimeConfig::parse(&bytes));
        let marker = marker.and_then(|bytes| config::parse_confirmed_origin(&bytes));
        let Some((config, (confirmed, origin))) = config.zip(marker) else {
            return Ok(false);
        };
        if !config.is_tunnel() || confirmed != config || origin != self.origin {
            return Ok(false);
        }
        let status = self.runtime.apply(Some(&config)).await;
        if status.is_running() {
            Ok(true)
        } else {
            Err(unavailable(status))
        }
    }

    /// `activateManagedTunnel`: runs a tunnel the relay has just confirmed, unless the link has
    /// changed meanwhile.
    async fn activate(
        &self,
        config: &RuntimeConfig,
        config_json: &str,
        retry: bool,
    ) -> Result<Option<RuntimeStatus>, ConnectError> {
        let mut delay = Duration::from_secs(1);
        loop {
            let status = {
                let _link = self.runtime.lock_link().await;
                if self.secrets.text(RUNTIME_CONFIG)?.as_deref() != Some(config_json) {
                    return Ok(None);
                }
                let status = self.runtime.apply(Some(config)).await;
                if status.is_running() {
                    let marker = config::confirmed_origin(config, &self.origin);
                    self.secrets.set(CONFIRMED_ORIGIN, &marker)?;
                    return Ok(Some(status));
                }
                status
            };
            if !retry || !status.is_retryable() {
                return Err(unavailable(status));
            }
            tokio::time::sleep(sleep_jitter(delay)).await;
            delay = (delay * 2).min(ACTIVATION_RETRY_MAX);
        }
    }

    fn managed_link(&self) -> Result<Option<ManagedLink>, ConnectError> {
        let read = |name: &str| self.secrets.text(name);
        let (config_json, relay_url) = (read(RUNTIME_CONFIG)?, read(RELAY_URL)?);
        let (cloud_user_id, credential) = (read(LINKED_USER_ID)?, read(ENVIRONMENT_CREDENTIAL)?);
        Ok((|| {
            Some(ManagedLink {
                config_json: config_json?,
                relay_url: relay_url?,
                cloud_user_id: cloud_user_id?,
                credential: credential?,
            })
        })())
    }

    /// The claims of a recovery proof; `action` and what it needs come after them.
    fn recovery_proof(
        &self,
        state: &SharedState,
        link: &ManagedLink,
        action: &str,
        tunnel_id: Option<&str>,
    ) -> Result<String, ConnectError> {
        let environment = &state.environment_id;
        let issuer = self.secrets.text(RELAY_ISSUER)?;
        let issued_at = time::now_ms().div_euclid(1000);
        let mut claims = json!({
            "iss": format!("t3-env:{environment}"),
            "aud": normalize_issuer(issuer.as_ref().unwrap_or(&link.relay_url)),
            "sub": environment,
            "jti": Uuid::new_v4().to_string(),
            "iat": issued_at,
            "exp": issued_at + 60,
            "environmentId": environment,
            "cloudUserId": link.cloud_user_id,
            "action": action,
        });
        if let Some(tunnel) = tunnel_id {
            claims["tunnelId"] = json!(tunnel);
        }
        claims["origin"] = self.origin.encode();
        self.key()?
            .sign(jwt::TUNNEL_RECOVERY, &claims)
            .ok_or(ConnectError::internal(
                "Could not sign the managed tunnel recovery request.",
            ))
    }

    /// `markLinkRevoked`: keeps the credentials, as a wrong clock can make a relay refuse them.
    /// Whether the refused link is still the stored one.
    async fn mark_revoked(
        &self,
        credential: &str,
        cause: &RelayError,
    ) -> Result<bool, ConnectError> {
        let _link = self.runtime.lock_link().await;
        if self.secrets.text(ENVIRONMENT_CREDENTIAL)?.as_deref() != Some(credential) {
            return Ok(false);
        }
        eprintln!(
            "T3 Connect no longer accepts this environment's link. Link it again to restore remote access. {}",
            cause.message
        );
        self.secrets.set(LINK_REVOKED, b"true")?;
        Ok(true)
    }

    /// `registerManagedTunnelRecovery`: tells the relay that the stored tunnel leads here, and
    /// starts it once the relay agrees.
    pub async fn register(
        &self,
        state: &SharedState,
        retry_start: bool,
    ) -> Result<Registration, ConnectError> {
        if !self.allowed {
            return Ok(Registration::NotLinked);
        }
        let Some(link) = self.managed_link()? else {
            return Ok(Registration::NotLinked);
        };
        let config = RuntimeConfig::parse(link.config_json.as_bytes());
        let Some(config) = config.filter(RuntimeConfig::is_tunnel) else {
            return Ok(Registration::NotLinked);
        };
        let Some(tunnel) = config.tunnel_id.as_deref() else {
            return Ok(Registration::RecoveryRequired(config));
        };
        let proof = self.recovery_proof(state, &link, "register", Some(tunnel))?;
        let url = format!(
            "{}/v1/environments/{}/tunnel/recovery",
            link.relay_url,
            uri_component(&state.environment_id)
        );
        let payload = json!({
            "cloudUserId": link.cloud_user_id,
            "tunnelId": tunnel,
            "origin": self.origin.encode(),
            "proof": proof,
        });
        let answer = self
            .post(
                &url,
                Some(&link.credential),
                &payload,
                relay::TIMEOUT,
                |body| match body["status"].as_str()? {
                    "ready" => Some(true),
                    "recovery_required" => Some(false),
                    _ => None,
                },
            )
            .await;
        let ready = match answer {
            Ok(ready) => ready,
            Err(error) if error.rejection == Rejection::Unauthorized => {
                return Ok(if self.mark_revoked(&link.credential, &error).await? {
                    Registration::Revoked
                } else {
                    Registration::Superseded
                });
            }
            Err(error) => return Err(error.into()),
        };
        self.secrets.remove(LINK_REVOKED)?;
        if !ready {
            return Ok(Registration::RecoveryRequired(config));
        }
        let status = self
            .activate(&config, &link.config_json, retry_start)
            .await?;
        Ok(status.map_or(Registration::Superseded, Registration::Ready))
    }

    /// `recoverManagedTunnel`: has the relay make the tunnel again. False when there is no link,
    /// or another than the one `expected` was read from.
    pub async fn recover(
        &self,
        state: &SharedState,
        expected: &RuntimeConfig,
    ) -> Result<bool, ConnectError> {
        if !self.allowed {
            return Ok(false);
        }
        let Some(link) = self.managed_link()? else {
            return Ok(false);
        };
        if RuntimeConfig::parse(link.config_json.as_bytes()).as_ref() != Some(expected) {
            return Ok(false);
        }
        let proof = self.recovery_proof(state, &link, "recover", None)?;
        let url = format!(
            "{}/v1/environments/{}/tunnel",
            link.relay_url,
            uri_component(&state.environment_id)
        );
        let payload = json!({
            "cloudUserId": link.cloud_user_id,
            "origin": self.origin.encode(),
            "proof": proof,
        });
        let recovered = self
            .post(
                &url,
                Some(&link.credential),
                &payload,
                relay::PROVISION_TIMEOUT,
                |body| {
                    decode_endpoint(&body["endpoint"])?;
                    RuntimeConfig::decode(&body["endpointRuntime"])
                },
            )
            .await;
        let recovered = match recovered {
            Ok(recovered) => recovered,
            Err(error) => {
                if error.rejection == Rejection::Unauthorized {
                    self.mark_revoked(&link.credential, &error).await?;
                }
                return Err(error.into());
            }
        };
        if !recovered.is_tunnel() {
            return Err(ConnectError::internal(
                "T3 Connect returned an unsupported managed tunnel configuration.",
            ));
        }
        let encoded = recovered.encode().to_string();
        {
            let _link = self.runtime.lock_link().await;
            if self.secrets.text(RUNTIME_CONFIG)?.as_ref() != Some(&link.config_json) {
                return Ok(false);
            }
            self.secrets.set(RUNTIME_CONFIG, encoded.as_bytes())?;
            self.secrets.remove(CONFIRMED_ORIGIN)?;
            self.secrets.remove(LINK_REVOKED)?;
        }
        let status = self.activate(&recovered, &encoded, true).await?;
        Ok(status.is_some())
    }

    async fn post<T>(
        &self,
        url: &str,
        token: Option<&str>,
        payload: &Value,
        timeout: Duration,
        decode: impl FnOnce(&Value) -> Option<T>,
    ) -> Result<T, RelayError> {
        let payload = Some(payload);
        relay::request(
            &self.http,
            Method::POST,
            url,
            token,
            payload,
            timeout,
            decode,
        )
        .await
    }

    /// `readCloudLinkState`.
    pub async fn link_state(&self) -> Result<Value, ConnectError> {
        self.read_link_state()
            .await
            .map_err(|error| error.during("Could not read environment relay configuration."))
    }

    async fn read_link_state(&self) -> Result<Value, ConnectError> {
        let read = |name: &str| self.secrets.text(name);
        let cloud_user_id = read(LINKED_USER_ID)?;
        let has_tunnel = self.secrets.get(RUNTIME_CONFIG)?.is_some();
        let is_on = |name: &str| read(name).map(|value| value.as_deref() == Some("true"));
        let connector = if has_tunnel {
            self.runtime.inspect().await
        } else {
            None
        };
        let mut link = json!({
            "linked": cloud_user_id.is_some(),
            "cloudUserId": cloud_user_id,
            "relayUrl": read(RELAY_URL)?,
            "relayIssuer": read(RELAY_ISSUER)?,
            "managedTunnelActive": has_tunnel,
            "publishAgentActivity": is_on(PUBLISH_AGENT_ACTIVITY)?,
            "holdWebhooksWhileOffline": is_on(HOLD_WEBHOOKS)?,
            "linkRevoked": cloud_user_id.is_some() && self.secrets.get(LINK_REVOKED)?.is_some(),
        });
        let pid = connector.as_ref().map(|connector| connector.pid);
        if let Some(reachability) = self.reachability.latest(has_tunnel, pid) {
            link["reachability"] = reachability;
        }
        // cloudflared learns it on connecting, before any check has passed.
        if let Some(hostname) = connector.and_then(|connector| connector.hostname) {
            link["tunnelHostname"] = json!(hostname);
        }
        Ok(link)
    }

    /// `unlink`.
    pub async fn unlink(&self, state: &SharedState) -> Result<Value, ConnectError> {
        let (result, request) = self
            .remove_link()
            .await
            .map_err(|error| error.during("Could not remove environment relay configuration."))?;
        if let Some(request) = request.filter(HostRequest::is_active)
            && let Ok(host) = self.host(state)
        {
            // Without it the relay lets the request expire.
            let _ = tokio::time::timeout(Duration::from_secs(5), host.cancel(&request)).await;
        }
        Ok(result)
    }

    async fn remove_link(&self) -> Result<(Value, Option<HostRequest>), ConnectError> {
        let _link = self.runtime.lock_link().await;
        // First and under its lock, so that an approval on its way cannot bring the link back.
        let request = {
            let _request = host_request::lock(&self.secrets).await?;
            host_request::remove_locked(&self.secrets)?
        };
        let status = self.runtime.apply(None).await;
        config::remove_link(&self.secrets)?;
        config::set_desired_link(&self.secrets, None)?;
        Ok((applied(&status), request))
    }

    /// What signs and sends this machine's own requests.
    pub fn host<'a>(&'a self, state: &'a SharedState) -> std::io::Result<Host<'a>> {
        Ok(Host {
            secrets: &self.secrets,
            environment_id: &state.environment_id,
            key: self.key()?,
            http: &self.http,
        })
    }

    fn own_link_proof(
        &self,
        state: &SharedState,
        relay_url: &str,
        challenge: String,
        managed: bool,
    ) -> Result<String, ConnectError> {
        let request = LinkProofRequest {
            challenge,
            relay_issuer: relay_url.to_owned(),
            endpoint: json!({
                "httpBaseUrl": self.origin.http(),
                "wsBaseUrl": self.origin.ws(),
                "providerKind": if managed { config::CLOUDFLARE_TUNNEL } else { "manual" },
            }),
        };
        self.make_link_proof(state, &request)
    }

    /// `reconcileDesiredLinkIfStillDesired`: makes the link the command line asked for, with its
    /// sign-in. `None` when it no longer asks.
    pub async fn reconcile(&self, state: &SharedState) -> Result<Option<LinkMode>, ConnectError> {
        if !self.allowed {
            return Ok(None);
        }
        let _link = self.runtime.lock_link().await;
        let Some(mode) = config::desired_link(&self.secrets)? else {
            return Ok(None);
        };
        self.link_as(state, mode)
            .await
            .map_err(|error| error.during(PERSIST_DESIRED_LINK))?;
        Ok(Some(mode))
    }

    async fn link_as(&self, state: &SharedState, mode: LinkMode) -> Result<(), ConnectError> {
        let origin = self.loopback()?;
        let token = self
            .tokens
            .existing()
            .await?
            .ok_or(ConnectError::Unauthorized(
                "Run `t3 connect link` to authorize this environment.",
            ))?;
        let managed = mode == LinkMode::Managed;
        let relay_url = public_config::relay_url().ok_or(ConnectError::internal(
            "T3CODE_RELAY_URL must be configured as a secure absolute HTTPS origin.",
        ))?;
        let mut payload = json!({
            "notificationsEnabled": true,
            "liveActivitiesEnabled": true,
            "managedTunnelsEnabled": managed,
        });
        let challenge = self
            .post(
                &format!("{relay_url}/v1/client/environment-link-challenges"),
                Some(&token.access_token),
                &payload,
                relay::TIMEOUT,
                |body| {
                    text(&body["expiresAt"])?;
                    text(&body["challenge"])
                },
            )
            .await?;
        let proof = self.own_link_proof(state, &relay_url, challenge, managed)?;
        payload
            .as_object_mut()
            .expect("payload object")
            .shift_insert(0, "proof".into(), proof.into());
        let link = self
            .post(
                &format!("{relay_url}/v1/client/environment-links"),
                Some(&token.access_token),
                &payload,
                relay::PROVISION_TIMEOUT,
                |body| RelayConfig::from_link(&relay_url, body),
            )
            .await?;
        config::set_desired_link(&self.secrets, Some(mode))?;
        let options = Install {
            confirmed_origin: Some(origin),
            ..Install::default()
        };
        self.install(&link, options).await?;
        Ok(())
    }

    /// `linkFromHostRequest`: links with the challenge an approved request brought. False when the
    /// request was withdrawn meanwhile.
    pub async fn link_from_host_request(
        &self,
        state: &SharedState,
        request: &HostRequest,
        challenge: &str,
    ) -> Result<bool, ConnectError> {
        self.check_allowed()?;
        self.claim_host_request(state, request, challenge)
            .await
            .map_err(|error| error.during(PERSIST_DESIRED_LINK))
    }

    async fn claim_host_request(
        &self,
        state: &SharedState,
        request: &HostRequest,
        challenge: &str,
    ) -> Result<bool, ConnectError> {
        let origin = self.loopback()?;
        let _link = self.runtime.lock_link().await;
        let id = &request.request_id;
        if host_request::read_active(&self.secrets, id)?.is_none() {
            return Ok(false);
        }
        let relay_url = &request.relay_url;
        let proof = self.own_link_proof(state, relay_url, challenge.to_owned(), true)?;
        let link = self
            .post(
                &format!("{relay_url}/v1/host-requests/{}/link", uri_component(id)),
                None,
                &json!({"proof": proof}),
                relay::PROVISION_TIMEOUT,
                |body| RelayConfig::from_link(relay_url, body),
            )
            .await?;
        // An unlink that finished during the call wins, so the request is read again under its lock.
        let _request = host_request::lock(&self.secrets).await?;
        let Some(current) = host_request::read_active(&self.secrets, id)? else {
            return Ok(false);
        };
        let options = Install {
            confirmed_origin: Some(origin),
            replace_revoked: true,
        };
        self.install(&link, options).await?;
        host_request::mark_linked(&self.secrets, current)?;
        Ok(true)
    }

    /// `releaseManagedTunnelOnShutdown`: gives back the tunnel the command line asked for. One a
    /// web or mobile client asked for is recovered by its credential, or expires at the relay.
    pub async fn release(
        &self,
        state: &SharedState,
        updating: impl FnOnce() -> bool,
    ) -> Result<bool, ConnectError> {
        let Some(stored) = self.secrets.get(RUNTIME_CONFIG)? else {
            return Ok(false);
        };
        if config::desired_link(&self.secrets)? != Some(LinkMode::Managed) {
            return Ok(false);
        }
        // A new tunnel takes minutes to be found, so an update keeps this one.
        if updating() {
            eprintln!("Keeping the managed tunnel across the update restart");
            return Ok(false);
        }
        let installed = self.secrets.text(RELAY_URL)?;
        let installed = installed.and_then(|url| public_config::secure_relay_origin(&url));
        let Some(relay_url) =
            public_config::relay_url().filter(|url| Some(url) == installed.as_ref())
        else {
            return Ok(false);
        };
        let Some(token) = self.tokens.existing().await? else {
            return Ok(false);
        };
        self.runtime.apply(None).await;
        let released = relay::request(
            &self.strict_http,
            Method::DELETE,
            &format!(
                "{relay_url}/v1/client/environment-links/{}/tunnel",
                uri_component(&state.environment_id)
            ),
            Some(&token.access_token),
            None,
            relay::PROVISION_TIMEOUT,
            ok_response,
        )
        .await?;
        // `false` means that the tunnel is being made again, and its configuration still counts.
        if !released {
            return Ok(false);
        }
        // A quick restart may have stored another one by now.
        if self.secrets.get(RUNTIME_CONFIG)? == Some(stored) {
            self.secrets.remove(RUNTIME_CONFIG)?;
            self.secrets.remove(CONFIRMED_ORIGIN)?;
        }
        Ok(true)
    }

    /// A call this environment's own credential authorizes; `None` when there is no link.
    pub async fn environment_post<T>(
        &self,
        state: &SharedState,
        http: &reqwest::Client,
        path: &str,
        payload: Option<&Value>,
        decode: impl FnOnce(&Value) -> Option<T>,
    ) -> Result<Option<T>, RelayError> {
        let Some((relay_url, credential)) = config::relay_connection(&self.secrets) else {
            return Ok(None);
        };
        let url = format!(
            "{relay_url}/v1/environments/{}/{path}",
            uri_component(&state.environment_id)
        );
        let answer = relay::request(
            http,
            Method::POST,
            &url,
            Some(&credential),
            payload,
            relay::TIMEOUT,
            decode,
        );
        answer.await.map(Some)
    }

    async fn push_hold_webhooks(
        &self,
        state: &SharedState,
        hold: bool,
    ) -> Result<(), ConnectError> {
        let payload = json!({"holdWebhooksWhileOffline": hold});
        self.environment_post(
            state,
            &self.http,
            "link-preferences",
            Some(&payload),
            |body| body["holdWebhooksWhileOffline"].as_bool(),
        )
        .await
        .map_err(|error| ConnectError::Internal {
            message: "Could not update T3 Connect webhook settings.",
            cause: Some(error.message),
        })?
        .map(|_| ())
        .ok_or(ConnectError::BadRequest(NOT_LINKED))
    }

    /// `updatePreferences`. The caller lets it finish, so that it is saved whole or rolled back.
    pub async fn update_preferences(
        &self,
        state: &SharedState,
        publish: bool,
        hold: Option<bool>,
    ) -> Result<Value, ConnectError> {
        self.check_allowed()?;
        {
            let _one = self.preferences.lock().await;
            self.save_preferences(state, publish, hold).await?;
        }
        self.read_link_state()
            .await
            .map_err(|error| error.during(READ_PREFERENCES))
    }

    async fn save_preferences(
        &self,
        state: &SharedState,
        publish: bool,
        hold: Option<bool>,
    ) -> Result<(), ConnectError> {
        let read = |name: &str| {
            let value = self.secrets.get(name);
            value.map_err(|error| ConnectError::Secret(error).during(READ_PREFERENCES))
        };
        let save = |name: &str, value: bool| {
            let saved = self.secrets.set(name, value.to_string().as_bytes());
            saved.map_err(|error| ConnectError::Secret(error).during(PERSIST_PREFERENCES))
        };
        // What a rollback returns to is read before anything changes.
        let previous_publish = read(PUBLISH_AGENT_ACTIVITY)?;
        let previous_hold = read(HOLD_WEBHOOKS)?.as_deref() == Some(b"true");
        save(PUBLISH_AGENT_ACTIVITY, publish)?;
        if let Some(hold) = hold {
            let mut changed = self.push_hold_webhooks(state, hold).await;
            if changed.is_ok() {
                changed = save(HOLD_WEBHOOKS, hold);
                if changed.is_err()
                    && previous_hold != hold
                    && let Err(error) = self.push_hold_webhooks(state, previous_hold).await
                {
                    rollback_failed(&error);
                }
            }
            if changed.is_err() {
                let restored = match &previous_publish {
                    None => self.secrets.remove(PUBLISH_AGENT_ACTIVITY),
                    Some(value) => self.secrets.set(PUBLISH_AGENT_ACTIVITY, value),
                };
                if let Err(error) = restored {
                    rollback_failed(&error);
                }
            }
            changed?;
        }
        self.awareness.request_catch_up();
        Ok(())
    }

    /// `updateLiveActivityPreference`.
    pub async fn update_live_activity(
        &self,
        state: &SharedState,
        enabled: bool,
    ) -> Result<Value, ConnectError> {
        self.check_allowed()?;
        let _link = self.runtime.lock_link().await;
        let read = |name: &str| {
            let value = self.secrets.text(name);
            value.map_err(|error| ConnectError::Secret(error).during(UPDATE_LIVE_ACTIVITY))
        };
        let (cloud_user_id, revoked) = (read(LINKED_USER_ID)?, read(LINK_REVOKED)?.is_some());
        let Some(cloud_user_id) = cloud_user_id.filter(|_| !revoked) else {
            return Ok(json!({"ok": false}));
        };
        let payload = json!({"cloudUserId": cloud_user_id, "liveActivitiesEnabled": enabled});
        let updated = self
            .environment_post(
                state,
                &self.strict_http,
                "live-activity-preference",
                Some(&payload),
                ok_response,
            )
            .await
            .map_err(|error| ConnectError::Internal {
                message: UPDATE_LIVE_ACTIVITY,
                cause: Some(error.message),
            })?;
        Ok(json!({"ok": updated.unwrap_or(false)}))
    }

    /// Checks a relay's signed request and spends it: another one with the same id is refused.
    fn verify_signed(
        &self,
        state: &SharedState,
        proof: &str,
        kind: Signed,
    ) -> Result<Verified, ConnectError> {
        let missing = |message: &'static str| ConnectError::internal(message);
        let key = self.secrets.text(MINT_PUBLIC_KEY)?.ok_or(missing(
            "Cloud mint public key is not installed for this environment.",
        ))?;
        let issuer = match self.secrets.text(RELAY_ISSUER)? {
            Some(issuer) => issuer,
            None => self.secrets.text(RELAY_URL)?.ok_or(missing(
                "Cloud relay issuer is not installed for this environment.",
            ))?,
        };
        let linked = self
            .secrets
            .text(LINKED_USER_ID)
            .map_err(|error| {
                ConnectError::Secret(error).during("Could not read the linked cloud account.")
            })?
            .ok_or(missing(
                "Cloud linked user is not installed for this environment.",
            ))?;
        let now_ms = time::now_ms();
        let issuer = normalize_issuer(&issuer).to_owned();
        let (typ, scope) = match kind {
            Signed::Health => (jwt::HEALTH_REQUEST, "environment:status"),
            Signed::Mint => (jwt::MINT_REQUEST, "environment:connect"),
        };
        let expected = jwt::Expected {
            typ,
            issuer: &issuer,
            audience: &format!("t3-env:{}", state.environment_id),
            max_age_s: jwt::MAX_TOKEN_AGE_S,
        };
        let claims = jwt::verify(&key, proof, &expected, now_ms)
            .filter(|claims| {
                is_request_of(claims, kind, scope, now_ms.div_euclid(1000))
                    && text(&claims["environmentId"]).as_ref() == Some(&state.environment_id)
                    && text(&claims["sub"]).as_ref() == Some(&linked)
            })
            .ok_or(kind.rejected())?;
        let nonce = text(&claims["nonce"]).unwrap_or_default();
        let jti = text(&claims["jti"]).unwrap_or_default();
        let (jti_prefix, nonce_prefix) = match kind {
            Signed::Health => ("cloud-health-jti-", "cloud-health-nonce-"),
            Signed::Mint => ("cloud-mint-jti-", "cloud-mint-nonce-"),
        };
        let spent_at = time::format_iso(now_ms);
        let mut fresh = true;
        for (prefix, value) in [(jti_prefix, &jti), (nonce_prefix, &nonce)] {
            // The relay's text must not name a file; its digest is safe and has a fixed length.
            let marker = format!("{prefix}{:x}", Sha256::digest(value.as_bytes()));
            match self.secrets.create(&marker, spent_at.as_bytes()) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => fresh = false,
                Err(error) => return Err(error.into()),
            }
        }
        if !fresh {
            return Err(kind.replayed());
        }
        Ok(Verified {
            claims,
            issuer,
            nonce,
            now_ms,
        })
    }

    /// `answerHealthRequest`: a signed statement that this environment is up.
    pub fn answer_health(&self, state: &SharedState, proof: &str) -> Result<Value, ConnectError> {
        self.check_allowed()?;
        self.make_health(state, proof)
            .map_err(|error| error.during("Could not answer cloud health request."))
    }

    fn make_health(&self, state: &SharedState, proof: &str) -> Result<Value, ConnectError> {
        let request = self.verify_signed(state, proof, Signed::Health)?;
        let environment = &state.environment_id;
        let descriptor = state.descriptor();
        let checked_at = time::format_iso(request.now_ms);
        let now = request.now_ms.div_euclid(1000);
        let claims = json!({
            "iss": format!("t3-env:{environment}"),
            "aud": request.issuer,
            "sub": environment,
            "jti": Uuid::new_v4().to_string(),
            "iat": now,
            "exp": now + MAX_PROOF_LIFETIME_S,
            "environmentId": environment,
            "requestNonce": request.nonce,
            "status": "online",
            "descriptor": descriptor,
            "checkedAt": checked_at,
        });
        let proof = self.key()?.sign(jwt::HEALTH_RESPONSE, &claims);
        Ok(json!({
            "environmentId": environment,
            "status": "online",
            "descriptor": descriptor,
            "checkedAt": checked_at,
            "proof": proof.ok_or(ConnectError::internal("Failed to sign cloud health JWT."))?,
        }))
    }

    /// `mintCredential`: a pairing credential for the device the relay vouches for, which only
    /// that device's key can redeem.
    pub async fn mint_credential(
        &self,
        state: &SharedState,
        proof: &str,
    ) -> Result<Value, ConnectError> {
        self.check_allowed()?;
        self.make_credential(state, proof)
            .await
            .map_err(|error| error.during("Could not issue cloud connection credential."))
    }

    async fn make_credential(
        &self,
        state: &SharedState,
        proof: &str,
    ) -> Result<Value, ConnectError> {
        let request = self.verify_signed(state, proof, Signed::Mint)?;
        let environment = &state.environment_id;
        let thumbprint = text(&request.claims["clientProofKeyThumbprint"]).unwrap_or_default();
        let approve = state.host.settings.get()["requireConnectDeviceApproval"] == true;
        let (inner, device) = (state.clone(), thumbprint.clone());
        let issued = state
            .write(move |connection| {
                inner
                    .auth
                    .issue_connect_credential(connection, &device, approve)
            })
            .await
            .map_err(|error| ConnectError::Internal {
                message: if approve {
                    "Failed to update T3 Connect devices."
                } else {
                    "Failed to create pairing link."
                },
                cause: Some(error.to_string()),
            })?;
        let claims = json!({
            "iss": format!("t3-env:{environment}"),
            "aud": request.issuer,
            "sub": environment,
            "jti": Uuid::new_v4().to_string(),
            "iat": request.now_ms.div_euclid(1000),
            "exp": issued.expires_at_ms.div_euclid(1000),
            "environmentId": environment,
            "clientProofKeyThumbprint": thumbprint,
            "requestNonce": request.nonce,
            "credential": issued.credential,
        });
        let proof = self.key()?.sign(jwt::MINT_RESPONSE, &claims);
        Ok(json!({
            "credential": issued.credential,
            "expiresAt": time::format_iso(issued.expires_at_ms),
            "proof": proof.ok_or(ConnectError::internal("Failed to sign cloud mint JWT."))?,
        }))
    }
}

/// Whether verified claims are a `RelayCloud…ProofPayload` that asks for exactly `scope`.
fn is_request_of(claims: &Map<String, Value>, kind: Signed, scope: &str, now: i64) -> bool {
    let filled = |name: &str| claims.get(name).and_then(text);
    let whole = |name: &str| {
        let value = claims.get(name).and_then(Value::as_f64);
        value.filter(|value| value.fract() == 0.0)
    };
    let (Some(iat), Some(exp)) = (whole("iat"), whole("exp")) else {
        return false;
    };
    let common = ["iss", "sub", "jti", "environmentId", "nonce"];
    let shaped = common.iter().all(|name| filled(name).is_some())
        && claims
            .get("aud")
            .is_some_and(|audience| text(audience).is_some())
        && claims.get("scope") == Some(&json!([scope]))
        && match kind {
            Signed::Health => true,
            Signed::Mint => {
                let key = filled("clientProofKeyThumbprint");
                key.is_some()
                    && claims.get("cnf").and_then(|cnf| text(&cnf["jkt"])) == key
                    && claims.get("deviceId").is_none_or(|id| text(id).is_some())
            }
        };
    shaped
        && exp > iat
        && exp - iat <= MAX_PROOF_LIFETIME_S as f64
        && iat <= (now + CLOCK_SKEW_S) as f64
}
