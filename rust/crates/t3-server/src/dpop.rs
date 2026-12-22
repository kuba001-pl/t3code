//! DPoP proofs (`apps/server/src/auth/dpop.ts`, `packages/shared/src/dpop.ts`): a client signs
//! each request with its own P-256 key, so a token read off the wire is useless without it.

use std::path::Path;

use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::auth::{CredentialFailure, header};
use crate::secrets::SecretStore;
use crate::time;

/// How far a proof's `iat` may sit from this clock, either way.
const MAX_CLOCK_SKEW_SECONDS: i64 = 300;
const REPLAY_MARKER_PREFIX: &str = "dpop-proof-";
/// The Node server's T3 Connect markers share the folder and the sweep.
const SWEPT_PREFIXES: [&str; 5] = [
    REPLAY_MARKER_PREFIX,
    "cloud-mint-nonce-",
    "cloud-mint-jti-",
    "cloud-health-nonce-",
    "cloud-health-jti-",
];
const REPLAY_MARKER_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// `DpopFailureReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DpopFailure {
    InvalidProof,
    TimeWindow,
    KeyMismatch,
    RequestMismatch,
    TokenMismatch,
    Replay,
}

impl DpopFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidProof => "invalid_proof",
            Self::TimeWindow => "time_window",
            Self::KeyMismatch => "key_mismatch",
            Self::RequestMismatch => "request_mismatch",
            Self::TokenMismatch => "token_mismatch",
            Self::Replay => "replay",
        }
    }
}

/// Handlers see only headers, so the method and address a proof must name travel in this one.
/// [`stamp_target`] drops whatever a client sent under it. Webhooks are left alone: they carry no
/// proof, and their headers reach the delivery log and the prompt, where the address would give
/// away the hook's token.
const TARGET_HEADER: &str = "t3-request-target";

pub async fn stamp_target(mut request: Request, next: Next) -> Response {
    if request.uri().path().starts_with("/api/hooks/") {
        return next.run(request).await;
    }
    let target = HeaderValue::from_str(&format!("{} {}", request.method(), request.uri()));
    let headers = request.headers_mut();
    headers.remove(TARGET_HEADER);
    if let Ok(target) = target {
        headers.insert(TARGET_HEADER, target);
    }
    next.run(request).await
}

/// `requestUrl`: the address the client used, as the Host header and a TLS proxy report it.
fn request_target(headers: &HeaderMap) -> Option<(&str, url::Url)> {
    let (method, path) = header(headers, TARGET_HEADER)?.split_once(' ')?;
    let scheme = match header(headers, "x-forwarded-proto") {
        Some("https") => "https",
        _ => "http",
    };
    let host = header(headers, "host").unwrap_or("localhost");
    let base = url::Url::parse(&format!("{scheme}://{host}")).ok()?;
    Some((method, base.join(path).ok()?))
}

/// A proof that passed every check but replay; [`Proof::consume`] is what spends it.
#[derive(Debug, Clone)]
pub struct Proof {
    pub thumbprint: String,
    jti: String,
    iat: i64,
}

impl Proof {
    /// Records the proof's `jti`, so presenting it again fails.
    pub fn consume(&self, secrets: &SecretStore) -> Result<(), CredentialFailure> {
        let key = sha256_base64url(format!("{}:{}", self.thumbprint, self.jti).as_bytes());
        let marker = format!(
            "thumbprint={}\njti={}\niat={}\nconsumedAt={}",
            self.thumbprint,
            self.jti,
            self.iat,
            time::now_iso()
        );
        match secrets.create(&format!("{REPLAY_MARKER_PREFIX}{key}"), marker.as_bytes()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(CredentialFailure::Dpop(DpopFailure::Replay))
            }
            Err(_) => Err(CredentialFailure::Unavailable),
        }
    }
}

/// `checkRequestDpopProof`: checks a request's proof without recording it. `proof` overrides the
/// header for requests that cannot carry one, such as a browser's WebSocket upgrade.
pub fn check_request(
    headers: &HeaderMap,
    proof: Option<&str>,
    expected_thumbprint: Option<&str>,
    expected_access_token: Option<&str>,
) -> Result<Proof, CredentialFailure> {
    let (method, url) = request_target(headers).ok_or(CredentialFailure::Invalid)?;
    let sent: Vec<&str> = headers
        .get_all("dpop")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    let sent = sent.join(", ");
    verify(
        proof.unwrap_or(&sent),
        method,
        url,
        time::now_ms().div_euclid(1000),
        expected_thumbprint,
        expected_access_token,
    )
    .map_err(CredentialFailure::Dpop)
}

fn verify(
    proof: &str,
    method: &str,
    mut url: url::Url,
    now_seconds: i64,
    expected_thumbprint: Option<&str>,
    expected_access_token: Option<&str>,
) -> Result<Proof, DpopFailure> {
    const INVALID: DpopFailure = DpopFailure::InvalidProof;
    let parts: Vec<&str> = proof.split('.').collect();
    let [head, body, signature] = parts[..] else {
        return Err(INVALID);
    };
    let json =
        |part: &str| -> Option<Value> { serde_json::from_slice(&decode_base64url(part)?).ok() };
    let head_json = json(head).ok_or(INVALID)?;
    let claims = json(body).ok_or(INVALID)?;
    let jwk = &head_json["jwk"];
    let filled = |value: &Value| {
        value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .ok_or(INVALID)
    };
    if head_json["typ"] != "dpop+jwt"
        || head_json["alg"] != "ES256"
        || jwk["kty"] != "EC"
        || jwk["crv"] != "P-256"
        || jwk.get("d").is_some()
    {
        return Err(INVALID);
    }
    let (x, y) = (filled(&jwk["x"])?, filled(&jwk["y"])?);
    let (htm, htu, jti) = (
        filled(&claims["htm"])?,
        filled(&claims["htu"])?,
        filled(&claims["jti"])?,
    );
    let iat = safe_integer(&claims["iat"]).ok_or(INVALID)?;
    let ath = match claims.get("ath") {
        None => None,
        Some(ath) => Some(ath.as_str().ok_or(INVALID)?),
    };

    let thumbprint = thumbprint(&x, &y);
    if expected_thumbprint.is_some_and(|expected| expected != thumbprint) {
        return Err(DpopFailure::KeyMismatch);
    }
    url.set_query(None);
    url.set_fragment(None);
    if htm.to_uppercase() != method.to_uppercase() || htu != url.as_str() {
        return Err(DpopFailure::RequestMismatch);
    }
    if let Some(token) = expected_access_token
        && ath != Some(sha256_base64url(token.as_bytes()).as_str())
    {
        return Err(DpopFailure::TokenMismatch);
    }

    let mut key = vec![0x04];
    for coordinate in [&x, &y] {
        let bytes = decode_canonical(coordinate).ok_or(INVALID)?;
        if bytes.len() != 32 {
            return Err(INVALID);
        }
        key.extend(bytes);
    }
    let signature = decode_canonical(signature).ok_or(INVALID)?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, key)
        .verify(format!("{head}.{body}").as_bytes(), &signature)
        .map_err(|_| INVALID)?;
    if (now_seconds - iat).abs() > MAX_CLOCK_SKEW_SECONDS {
        return Err(DpopFailure::TimeWindow);
    }
    Ok(Proof {
        thumbprint,
        jti,
        iat,
    })
}

/// RFC 7638 over the members in name order.
fn thumbprint(x: &str, y: &str) -> String {
    let (x, y) = (Value::from(x), Value::from(y));
    sha256_base64url(format!(r#"{{"crv":"P-256","kty":"EC","x":{x},"y":{y}}}"#).as_bytes())
}

fn sha256_base64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(bytes))
}

/// `Schema.Int`: a JSON number JavaScript holds exactly as an integer, `1.0` included.
fn safe_integer(value: &Value) -> Option<i64> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number.abs() <= MAX_SAFE).then_some(number as i64)
}

/// Effect's `Base64Url.decode`, which also takes padding, line breaks and stray trailing bits.
fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    use base64::alphabet::URL_SAFE;
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &URL_SAFE,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    LENIENT.decode(text.replace(['\r', '\n'], "")).ok()
}

fn decode_canonical(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).ok()
}

/// `pruneExpiredReplayMarkers`, hourly: past a day the time check alone refuses a replay.
pub fn start_marker_sweep(secrets_dir: std::path::PathBuf) {
    tokio::spawn(async move {
        let mut hourly = tokio::time::interval(std::time::Duration::from_secs(60 * 60));
        loop {
            hourly.tick().await;
            let dir = secrets_dir.clone();
            let _ = tokio::task::spawn_blocking(move || sweep_markers(&dir)).await;
        }
    });
}

fn sweep_markers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let expired = name.ends_with(".bin")
            && SWEPT_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > REPLAY_MARKER_MAX_AGE));
        if expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;

    fn sign(key: &EcdsaKeyPair, claims: &Value) -> String {
        let point = key.public_key().as_ref();
        let head = json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": {
            "kty": "EC", "crv": "P-256",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&point[33..]),
        }});
        let encode = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
        let input = format!("{}.{}", encode(&head), encode(claims));
        let signature = key.sign(&SystemRandom::new(), input.as_bytes()).unwrap();
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()))
    }

    fn key() -> EcdsaKeyPair {
        let random = SystemRandom::new();
        let algorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(algorithm, &random).unwrap();
        EcdsaKeyPair::from_pkcs8(algorithm, pkcs8.as_ref(), &random).unwrap()
    }

    #[test]
    fn a_proof_covers_one_request_with_one_token_from_one_key() {
        let (own, other) = (key(), key());
        let claims = |iat: i64| {
            json!({"htm": "POST", "htu": "http://box:3773/api/x", "jti": "1", "iat": iat,
                "ath": sha256_base64url(b"token")})
        };
        let check = |proof: &str, method: &str, url: &str, thumb: Option<&str>, token: &str| {
            verify(proof, method, url.parse().unwrap(), NOW, thumb, Some(token))
        };
        let url = "http://box:3773/api/x?query=ignored";
        let proof = sign(&own, &claims(NOW - 300));
        let accepted = check(&proof, "POST", url, None, "token").unwrap();
        let thumb = Some(accepted.thumbprint.as_str());
        assert!(check(&proof, "POST", url, thumb, "token").is_ok());

        let refused = |proof: &str, method: &str, url: &str, token: &str| {
            check(proof, method, url, thumb, token).unwrap_err()
        };
        assert_eq!(
            refused(&proof, "GET", url, "token"),
            DpopFailure::RequestMismatch
        );
        assert_eq!(
            refused(&proof, "POST", "http://box:3773/api/y", "token"),
            DpopFailure::RequestMismatch
        );
        assert_eq!(
            refused(&proof, "POST", url, "stolen"),
            DpopFailure::TokenMismatch
        );
        let late = sign(&own, &claims(NOW - 301));
        assert_eq!(
            refused(&late, "POST", url, "token"),
            DpopFailure::TimeWindow
        );
        let foreign = sign(&other, &claims(NOW));
        assert_eq!(
            refused(&foreign, "POST", url, "token"),
            DpopFailure::KeyMismatch
        );
        // The key's own header over a signature another key made.
        let head = proof.split('.').next().unwrap();
        let rest = foreign.split_once('.').unwrap().1;
        assert_eq!(
            refused(&format!("{head}.{rest}"), "POST", url, "token"),
            DpopFailure::InvalidProof
        );
    }

    #[test]
    fn a_proof_is_spent_once() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretStore::new(dir.path().to_owned());
        let proof = Proof {
            thumbprint: "key".into(),
            jti: "1".into(),
            iat: NOW,
        };
        assert_eq!(proof.consume(&secrets), Ok(()));
        assert_eq!(
            proof.consume(&secrets),
            Err(CredentialFailure::Dpop(DpopFailure::Replay))
        );
    }
}
