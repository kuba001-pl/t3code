//! `t3 connect --for` (`cloud/HostEnrollment.ts`): the command line files a request and exits.
//! The server polls it with proofs signed by the environment's key and, once a signed-in device
//! has approved it, links exactly once.

use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::config::{LINK_REVOKED, LINKED_USER_ID, text};
use super::jwt::{self, normalize_issuer};
use super::keys::EnvironmentKey;
use super::relay;
use super::selection_lock::SelectionLock;
use crate::mcp::tools::threads::uri_component;
use crate::secrets::SecretStore;
use crate::time;

const HOST_REQUEST: &str = "cloud-host-request";
const RETRY_HINT: &str = "Run `t3 connect --for <email>` to ask again.";
const TIMEOUT: Duration = Duration::from_secs(15);
/// Crockford base32: no I, L, O or U, so a code is easy to read aloud and compare.
const CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// `LocalHostRequest`. No secret: the id of a request confers nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRequest {
    pub request_id: String,
    pub relay_url: String,
    pub host_key_thumbprint: String,
    pub masked_address: String,
    /// A status of the relay's, or `failed`: the approval is spent but this machine is not linked.
    pub status: String,
    pub expires_at: String,
    pub last_error: Option<String>,
}

pub fn is_active_status(status: &str) -> bool {
    matches!(status, "pending" | "approved")
}

fn relay_status(value: &Value) -> Option<&str> {
    value.as_str().filter(|status| {
        matches!(
            *status,
            "pending" | "approved" | "linked" | "rejected" | "cancelled" | "expired"
        )
    })
}

impl HostRequest {
    fn decode(record: &Value) -> Option<Self> {
        let plain = |name: &str| record[name].as_str().map(str::to_owned);
        let status = &record["status"];
        Some(Self {
            request_id: plain("requestId")?,
            relay_url: plain("relayUrl")?,
            host_key_thumbprint: plain("hostKeyThumbprint")?,
            masked_address: plain("maskedAddress")?,
            status: match status.as_str()? {
                "failed" => "failed".to_owned(),
                _ => relay_status(status)?.to_owned(),
            },
            expires_at: plain("expiresAt")?,
            last_error: match record.get("lastError")? {
                Value::Null => None,
                error => Some(error.as_str()?.to_owned()),
            },
        })
    }

    fn encode(&self) -> Value {
        json!({
            "requestId": self.request_id,
            "relayUrl": self.relay_url,
            "hostKeyThumbprint": self.host_key_thumbprint,
            "maskedAddress": self.masked_address,
            "status": self.status,
            "expiresAt": self.expires_at,
            "lastError": self.last_error,
        })
    }

    pub fn is_active(&self) -> bool {
        is_active_status(&self.status)
    }

    /// `hostRequestCode`: what this machine and the approving device both show, e.g. `7KQ2-M9XD`.
    pub fn code(&self) -> String {
        let digest = Sha256::digest(format!(
            "t3-host-request-code-v1:{}:{}",
            self.request_id, self.host_key_thumbprint
        ));
        let bits = digest[..5]
            .iter()
            .fold(0u64, |bits, byte| (bits << 8) | u64::from(*byte));
        let code: String = (0..8)
            .rev()
            .map(|place| char::from(CODE_ALPHABET[(bits >> (place * 5)) as usize & 31]))
            .collect();
        format!("{}-{}", &code[..4], &code[4..])
    }
}

/// `maskHostRequestAddress`.
fn mask_address(address: &str) -> String {
    match address.rfind('@').filter(|at| *at > 0) {
        Some(at) => {
            let first = address.chars().next().unwrap_or_default();
            format!("{first}***{}", &address[at..])
        }
        None => "***".to_owned(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HostRequestError {
    /// The relay refused the call. `status` is the request's own on a conflict.
    #[error("{message}")]
    Refused {
        code: String,
        reason: Option<String>,
        status: Option<String>,
        message: String,
    },
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Secret(#[from] std::io::Error),
}

impl HostRequestError {
    fn unreachable() -> Self {
        Self::Unavailable(
            "Could not reach T3 Connect. Check this machine's network connection.".into(),
        )
    }

    /// The final status, when the relay confirmed one or confirmed that the request is gone.
    fn terminal_status(&self) -> Option<&str> {
        match self {
            Self::Refused {
                status: Some(status),
                ..
            } => (!is_active_status(status)).then_some(status),
            Self::Refused { code, reason, .. }
                if code == "host_request_not_found"
                    || reason.as_deref() == Some("key_mismatch") =>
            {
                Some("expired")
            }
            _ => None,
        }
    }
}

/// `RelayHostRequestHostView`.
pub struct HostView {
    request_id: String,
    pub status: String,
    expires_at: String,
    /// What to link with, while the request is approved.
    challenge: Option<String>,
}

impl HostView {
    fn decode(view: &Value) -> Option<Self> {
        let request_id = text(&view["requestId"]).filter(|id| {
            id.strip_prefix("hr_").is_some_and(|id| {
                (16..=64).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            })
        })?;
        Some(Self {
            request_id,
            status: relay_status(&view["status"])?.to_owned(),
            expires_at: text(&view["expiresAt"])?,
            challenge: match view.get("challenge")? {
                Value::Null => None,
                challenge => Some(text(challenge)?),
            },
        })
    }
}

/// `withHostRequestLock`: held around changes of the request, across the command line and the
/// server.
pub async fn lock(secrets: &SecretStore) -> std::io::Result<SelectionLock> {
    SelectionLock::acquire(&secrets.directory().join(HOST_REQUEST)).await
}

/// `readLocalHostRequest`: a record this version cannot read counts as none, so that a new
/// request can replace it.
pub fn read(secrets: &SecretStore) -> std::io::Result<Option<HostRequest>> {
    let bytes = secrets.get(HOST_REQUEST)?;
    Ok(bytes.and_then(|bytes| HostRequest::decode(&serde_json::from_slice(&bytes).ok()?)))
}

fn write(secrets: &SecretStore, record: &HostRequest) -> std::io::Result<()> {
    secrets.set(HOST_REQUEST, record.encode().to_string().as_bytes())
}

/// The request with this id, while it is still this machine's open one.
pub fn read_active(
    secrets: &SecretStore,
    request_id: &str,
) -> std::io::Result<Option<HostRequest>> {
    let current = read(secrets)?;
    Ok(current.filter(|current| current.request_id == request_id && current.is_active()))
}

/// Forgets the saved request and returns it. The caller holds the [`lock`].
pub fn remove_locked(secrets: &SecretStore) -> std::io::Result<Option<HostRequest>> {
    let previous = read(secrets)?;
    secrets.remove(HOST_REQUEST)?;
    Ok(previous)
}

/// Marks a request linked. The caller holds the [`lock`] and has read `current` under it.
pub fn mark_linked(secrets: &SecretStore, current: HostRequest) -> std::io::Result<()> {
    let linked = HostRequest {
        status: "linked".into(),
        last_error: None,
        ..current
    };
    write(secrets, &linked)
}

/// `updateHostRequestIfCurrent`: changes a request that is still the open one.
pub async fn update(
    secrets: &SecretStore,
    request_id: &str,
    change: impl FnOnce(&mut HostRequest),
) -> std::io::Result<Option<HostRequest>> {
    let _one = lock(secrets).await?;
    let Some(current) = read_active(secrets, request_id)? else {
        return Ok(None);
    };
    let mut next = current.clone();
    change(&mut next);
    if next != current {
        write(secrets, &next)?;
    }
    Ok(Some(next))
}

/// `isLinkedLocally`: this machine holds a link that was not revoked.
pub fn is_linked(secrets: &SecretStore) -> std::io::Result<bool> {
    Ok(secrets.get(LINKED_USER_ID)?.is_some() && secrets.get(LINK_REVOKED)?.is_none())
}

/// `hostReported`: what the machine says about itself; the approver sees it as reported.
pub fn reported(version: &str) -> Value {
    let short = |text: &str, units: usize| {
        let units: Vec<u16> = text.encode_utf16().take(units).collect();
        String::from_utf16_lossy(&units)
    };
    let host = crate::environment::hostname().unwrap_or_default();
    let host = short(crate::mcp_oauth::js_trim(&host), 128);
    let (platform, arch) = crate::host::relay_client::platform_key();
    json!({
        "hostName": if host.is_empty() { "unknown" } else { &host },
        "platform": platform,
        "arch": arch,
        "version": short(version, 64),
    })
}

/// What signs and sends the calls of a machine that has no account.
pub struct Host<'a> {
    pub secrets: &'a SecretStore,
    pub environment_id: &'a str,
    pub key: &'a EnvironmentKey,
    pub http: &'a reqwest::Client,
}

impl Host<'_> {
    fn sign(&self, relay_url: &str, claims: &Value) -> Option<String> {
        let now = time::now_ms().div_euclid(1000);
        let mut payload = json!({
            "iss": format!("t3-env:{}", self.environment_id),
            "aud": normalize_issuer(relay_url),
            "sub": self.environment_id,
            "jti": Uuid::new_v4().to_string(),
            "iat": now,
            "exp": now + 5 * 60,
            "environmentId": self.environment_id,
            "environmentPublicKey": self.key.public_pem.trim(),
        });
        for (name, value) in claims.as_object().into_iter().flatten() {
            payload[name] = value.clone();
        }
        self.key.sign(jwt::HOST_REQUEST, &payload)
    }

    async fn post(&self, url: &str, proof: &str) -> Result<HostView, HostRequestError> {
        let exchange = async {
            let response = self
                .http
                .post(url)
                .header("accept", "*/*")
                .header("content-type", "application/json")
                .body(json!({"proof": proof}).to_string())
                .send()
                .await
                .map_err(|_| HostRequestError::unreachable())?;
            let status = response.status().as_u16();
            let body = response.bytes().await.unwrap_or_default();
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            if (200..300).contains(&status) {
                return HostView::decode(&body).ok_or_else(|| {
                    HostRequestError::Unavailable(
                        "T3 Connect returned an unexpected response.".into(),
                    )
                });
            }
            let known = relay::protected_error(&body).filter(|_| text(&body["traceId"]).is_some());
            match known {
                Some(message) if status < 500 && status != 408 => Err(HostRequestError::Refused {
                    code: body["code"].as_str().unwrap_or_default().to_owned(),
                    reason: body["reason"].as_str().map(str::to_owned),
                    status: (body["_tag"] == "RelayHostRequestConflictError")
                        .then(|| body["status"].as_str().unwrap_or_default().to_owned()),
                    message,
                }),
                _ => Err(HostRequestError::Unavailable(format!(
                    "T3 Connect is unavailable (HTTP {status}). Retry later."
                ))),
            }
        };
        tokio::time::timeout(TIMEOUT, exchange)
            .await
            .unwrap_or_else(|_| Err(HostRequestError::unreachable()))
    }

    async fn act(&self, record: &HostRequest, action: &str) -> Result<HostView, HostRequestError> {
        let claims = json!({"action": action, "requestId": record.request_id});
        let proof = self.proof(&record.relay_url, &claims)?;
        let url = format!(
            "{}/v1/host-requests/{}/{action}",
            record.relay_url,
            uri_component(&record.request_id)
        );
        self.post(&url, &proof).await
    }

    fn proof(&self, relay_url: &str, claims: &Value) -> Result<String, HostRequestError> {
        self.sign(relay_url, claims).ok_or_else(|| {
            std::io::Error::other("the environment's signing key cannot be used").into()
        })
    }

    pub async fn cancel(&self, record: &HostRequest) -> Result<HostView, HostRequestError> {
        self.act(record, "cancel").await
    }

    /// `createHostRequest`: files a request and saves it in place of an earlier one, which it
    /// withdraws so that nobody can approve it anymore.
    pub async fn create(
        &self,
        relay_url: &str,
        address: &str,
        reported: &Value,
    ) -> Result<HostRequest, HostRequestError> {
        let thumbprint = self
            .key
            .thumbprint()
            .ok_or_else(|| std::io::Error::other("environment signing key is not SPKI PEM"))?;
        let (record, previous) = {
            // Held across the relay call, so that an unlink cannot finish before the save.
            let _one = lock(self.secrets).await?;
            let previous = read(self.secrets)?;
            let claims = json!({
                "action": "create",
                "address": address,
                "managedTunnelsEnabled": true,
                "reported": reported,
            });
            let proof = self.proof(relay_url, &claims)?;
            let view = self
                .post(&format!("{relay_url}/v1/host-requests"), &proof)
                .await?;
            let record = HostRequest {
                request_id: view.request_id,
                relay_url: relay_url.to_owned(),
                host_key_thumbprint: thumbprint,
                masked_address: mask_address(address),
                status: view.status,
                expires_at: view.expires_at,
                last_error: None,
            };
            write(self.secrets, &record)?;
            (record, previous)
        };
        if let Some(previous) = previous
            && previous.request_id != record.request_id
            && previous.is_active()
        {
            // Without it the earlier request only lasts until it expires.
            let _ = self.cancel(&previous).await;
        }
        Ok(record)
    }

    /// `stepHostEnrollment` up to the link: one poll of the open request.
    pub async fn poll(&self) -> Result<Step, HostRequestError> {
        let secrets = self.secrets;
        let Some(record) = read(secrets)?.filter(HostRequest::is_active) else {
            return Ok(Step::Done);
        };
        let id = record.request_id.clone();
        let view = match self.act(&record, "poll").await {
            Ok(view) => view,
            Err(error @ HostRequestError::Refused { .. }) => {
                // A rate limit or a proof refused for a wrong clock keeps the request open.
                update(secrets, &id, |request| match error.terminal_status() {
                    None => request.last_error = Some(error.to_string()),
                    Some(status) => {
                        request.status = status.to_owned();
                        request.last_error = Some(format!("{error}. {RETRY_HINT}"));
                    }
                })
                .await?;
                return Ok(Step::Again);
            }
            Err(error) => return Err(error),
        };
        // The approval is spent. A failed install that still stored the link counts, as the usual
        // start finishes its tunnel; anything else needs a new request.
        if view.status == "linked" {
            let linked = is_linked(secrets)?;
            update(secrets, &id, |request| {
                if linked {
                    request.status = "linked".into();
                    request.last_error = None;
                } else {
                    let error = record.last_error.as_deref().unwrap_or(
                        "The approval was used, but this machine did not finish linking.",
                    );
                    request.status = "failed".into();
                    request.last_error = Some(format!("{error} {RETRY_HINT}"));
                }
            })
            .await?;
            return Ok(Step::Done);
        }
        // Linked another way meanwhile; a later approval must not link a second time.
        if is_linked(secrets)? {
            let _ = self.cancel(&record).await;
            update(secrets, &id, |request| {
                request.status = "cancelled".into();
                request.last_error = Some("This machine is already linked.".into());
            })
            .await?;
            return Ok(Step::Done);
        }
        update(secrets, &id, |request| {
            request.status.clone_from(&view.status);
            request.expires_at.clone_from(&view.expires_at);
            request.last_error = None;
        })
        .await?;
        Ok(match view.challenge {
            Some(challenge) => Step::Link(record, challenge),
            None if is_active_status(&view.status) => Step::Again,
            None => Step::Done,
        })
    }
}

/// What a poll leaves to do.
pub enum Step {
    /// No request is open.
    Done,
    Again,
    /// The request was approved: link with this challenge.
    Link(HostRequest, String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_the_one_node_shows() {
        let request = HostRequest {
            request_id: "hr_0123456789abcdef".into(),
            relay_url: String::new(),
            host_key_thumbprint: "thumb".into(),
            masked_address: mask_address("theo@example.com"),
            status: "pending".into(),
            expires_at: String::new(),
            last_error: None,
        };
        assert_eq!(request.masked_address, "t***@example.com");
        assert_eq!(request.code(), "48C7-86DH");
    }
}
