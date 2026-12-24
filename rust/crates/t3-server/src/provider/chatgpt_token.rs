//! The identity token of a ChatGPT sign-in: signed by one of OpenAI's published keys, for this
//! app, not expired (`verifyIdToken` of `CodexChatGptAuth.ts`, `effect/jose`).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED, RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents, UnparsedPublicKey,
};
use serde_json::Value;

const CLOCK_TOLERANCE_SECS: f64 = 5.0;

#[derive(Debug, PartialEq)]
pub(super) enum Refused {
    /// The key set has no key for it, which a rotation explains.
    KeyNotFound,
    Invalid,
}

fn decode(part: &str) -> Result<Vec<u8>, Refused> {
    URL_SAFE_NO_PAD.decode(part).map_err(|_| Refused::Invalid)
}

/// The key a token names, among those that may sign with its algorithm.
fn select<'a>(keys: &'a [Value], algorithm: &str, kid: &Value) -> Result<&'a Value, Refused> {
    let family = |key: &Value| match algorithm {
        "RS256" => key["kty"] == "RSA",
        _ => key["kty"] == "EC" && key["crv"] == "P-256",
    };
    let allows = |key: &Value| {
        let operations = key["key_ops"].as_array();
        (kid.is_null() || key["kid"] == *kid)
            && (key["alg"].is_null() || key["alg"] == algorithm)
            && (key["use"].is_null() || key["use"] == "sig")
            && operations.is_none_or(|known| known.iter().any(|operation| operation == "verify"))
    };
    let mut found = keys.iter().filter(|key| family(key) && allows(key));
    match (found.next(), found.next()) {
        (Some(key), None) => Ok(key),
        (None, _) => Err(Refused::KeyNotFound),
        _ => Err(Refused::Invalid),
    }
}

fn verify_signature(key: &Value, algorithm: &str, signed: &[u8], signature: &[u8]) -> bool {
    let part = |name: &str| decode(key[name].as_str().unwrap_or_default()).unwrap_or_default();
    if algorithm == "RS256" {
        let (n, e) = (part("n"), part("e"));
        return RsaPublicKeyComponents { n: &n, e: &e }
            .verify(&RSA_PKCS1_2048_8192_SHA256, signed, signature)
            .is_ok();
    }
    let point = [vec![4], part("x"), part("y")].concat();
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
        .verify(signed, signature)
        .is_ok()
}

/// The claims of a valid token.
pub(super) fn verify(
    token: &str,
    keys: &[Value],
    issuer: &str,
    audience: &str,
    now_ms: i64,
) -> Result<Value, Refused> {
    let mut parts = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Refused::Invalid);
    };
    let read = |part: &str| -> Result<Value, Refused> {
        serde_json::from_slice(&decode(part)?).map_err(|_| Refused::Invalid)
    };
    let head = read(header)?;
    let algorithm = head["alg"].as_str().unwrap_or_default();
    if !matches!(algorithm, "RS256" | "ES256") || head.get("crit").is_some() {
        return Err(Refused::Invalid);
    }
    let key = select(keys, algorithm, &head["kid"])?;
    let signed = &token.as_bytes()[..header.len() + 1 + payload.len()];
    if !verify_signature(key, algorithm, signed, &decode(signature)?) {
        return Err(Refused::Invalid);
    }
    let claims = read(payload)?;
    let now = (now_ms / 1000) as f64;
    let for_us = match &claims["aud"] {
        Value::Array(audiences) => audiences.iter().any(|one| one == audience),
        one => one == audience,
    };
    let current = claims["exp"]
        .as_f64()
        .is_some_and(|expires| now < expires + CLOCK_TOLERANCE_SECS);
    let started = match &claims["nbf"] {
        Value::Null => true,
        from => from
            .as_f64()
            .is_some_and(|from| from <= now + CLOCK_TOLERANCE_SECS),
    };
    if claims["iss"] == issuer && for_us && current && started && claims["sub"].is_string() {
        Ok(claims)
    } else {
        Err(Refused::Invalid)
    }
}
