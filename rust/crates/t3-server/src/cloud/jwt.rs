//! Relay JWTs (`packages/shared/src/relayJwt.ts` over Effect's `jose/Jws` and `jose/Jwt`): Ed25519
//! tokens with an explicit type, issuer and audience. Everything Effect refuses is refused here.

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde_json::{Map, Value};

use crate::mcp_oauth::js_trim;

pub const LINK_PROOF: &str = "t3-env-link+jwt";
pub const MINT_REQUEST: &str = "t3-cloud-mint+jwt";
pub const HEALTH_REQUEST: &str = "t3-cloud-health+jwt";
pub const MINT_RESPONSE: &str = "t3-env-mint+jwt";
pub const HEALTH_RESPONSE: &str = "t3-env-health+jwt";
pub const ACTIVITY_PUBLISH: &str = "t3-env-activity+jwt";
pub const TUNNEL_RECOVERY: &str = "t3-env-managed-tunnel-recovery+jwt";
pub const HOOK_DELIVERY: &str = "t3-relay-hook-delivery+jwt";
pub const HOST_REQUEST: &str = "t3-env-host-request+jwt";

const CLOCK_TOLERANCE_S: f64 = 60.0;
/// `verifyRelayJwt`'s default `maxTokenAge`.
pub const MAX_TOKEN_AGE_S: f64 = 300.0;

const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
const SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// `Jws.Algorithm`: a header naming any other is malformed, not merely unexpected.
const EDDSA: &str = "EdDSA";

/// `normalizeRelayIssuer`.
pub fn normalize_issuer(value: &str) -> &str {
    js_trim(value).trim_end_matches('/')
}

/// `KeyFormat.fromPem`: exactly one block under `label`.
fn from_pem(text: &str, label: &str) -> Option<Vec<u8>> {
    let text = text.replace("\\n", "\n");
    let body = js_trim(&text)
        .strip_prefix(&format!("-----BEGIN {label}-----"))?
        .strip_suffix(&format!("-----END {label}-----"))?;
    let body = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))?;
    STANDARD
        .decode(body.replace("\r\n", "").replace('\n', ""))
        .ok()
}

fn to_pem(der: &[u8], label: &str) -> String {
    let text = STANDARD.encode(der);
    let lines: Vec<&str> = text
        .as_bytes()
        .chunks(64)
        .map(|line| std::str::from_utf8(line).expect("base64 is ASCII"))
        .collect();
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        lines.join("\n")
    )
}

/// The Ed25519 key of an SPKI PEM.
pub fn public_key(pem: &str) -> Option<[u8; 32]> {
    from_pem(pem, "PUBLIC KEY")?
        .strip_prefix(&SPKI_PREFIX)?
        .try_into()
        .ok()
}

/// A signing key; it has no `Debug`, so it cannot reach a log.
pub struct SigningKey(Ed25519KeyPair);

impl SigningKey {
    /// The key of a PKCS#8 PEM.
    pub fn from_pem(pem: &str) -> Option<Self> {
        let der = from_pem(pem, "PRIVATE KEY")?;
        let seed = der.strip_prefix(&PKCS8_PREFIX)?;
        Ed25519KeyPair::from_seed_unchecked(seed).ok().map(Self)
    }

    /// `signRelayJwt`: the claims keep the order they are given in.
    pub fn sign(&self, typ: &str, claims: &Value) -> String {
        let header = format!(r#"{{"alg":"{EDDSA}","typ":{}}}"#, Value::from(typ));
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature = self.0.sign(input.as_bytes());
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()))
    }
}

/// A new key as PEM texts: PKCS#8 private, SPKI public.
pub fn generate() -> std::io::Result<(String, String)> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(std::io::Error::other)?;
    let pair = Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let private = [&PKCS8_PREFIX[..], &seed].concat();
    let public = [&SPKI_PREFIX[..], pair.public_key().as_ref()].concat();
    Ok((
        to_pem(&private, "PRIVATE KEY"),
        to_pem(&public, "PUBLIC KEY"),
    ))
}

struct Parsed<'a> {
    header: Map<String, Value>,
    claims: Vec<u8>,
    signature: Vec<u8>,
    signed: &'a str,
}

fn json_object(bytes: &[u8]) -> Option<Map<String, Value>> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    match serde_json::from_slice(bytes).ok()? {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

/// `Jws.parse`: three canonical base64url segments under a header with nothing critical in it.
fn parse(token: &str) -> Option<Parsed<'_>> {
    let (signed, signature) = token.rsplit_once('.')?;
    let (header, claims) = signed.split_once('.')?;
    if claims.contains('.') {
        return None;
    }
    let header = json_object(&URL_SAFE_NO_PAD.decode(header).ok()?)?;
    let malformed = header.contains_key("crit")
        || header.contains_key("b64")
        || ["kid", "typ", "cty"]
            .iter()
            .any(|name| header.get(*name).is_some_and(|value| !value.is_string()));
    if malformed {
        return None;
    }
    Some(Parsed {
        header,
        claims: URL_SAFE_NO_PAD.decode(claims).ok()?,
        signature: URL_SAFE_NO_PAD.decode(signature).ok()?,
        signed,
    })
}

/// `decodeRelayJwt`: claims nobody has verified. Never authorize on them.
pub fn decode_unverified(token: &str) -> Option<Map<String, Value>> {
    let parsed = parse(token)?;
    // `ProtectedHeader.alg`: one of the algorithms Effect knows.
    let known = matches!(
        parsed.header.get("alg")?.as_str()?,
        "HS256"
            | "HS384"
            | "HS512"
            | "RS256"
            | "RS384"
            | "RS512"
            | "PS256"
            | "PS384"
            | "PS512"
            | "ES256"
            | "ES384"
            | "ES512"
            | EDDSA
    );
    json_object(&parsed.claims).filter(|_| known)
}

/// What a token must say to be accepted.
pub struct Expected<'a> {
    pub typ: &'a str,
    pub issuer: &'a str,
    pub audience: &'a str,
    pub max_age_s: f64,
}

fn media_type(value: &str) -> String {
    let value = value.to_lowercase();
    if value.contains('/') {
        value
    } else {
        format!("application/{value}")
    }
}

/// `verifyRelayJwt`: the claims of a token signed by `key` that is what `expected` says, with a
/// minute of tolerance for the clocks.
pub fn verify(
    key: &str,
    token: &str,
    expected: &Expected<'_>,
    now_ms: i64,
) -> Option<Map<String, Value>> {
    let key = public_key(key)?;
    let parsed = parse(token)?;
    if parsed.header.get("alg")? != EDDSA {
        return None;
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(parsed.signed.as_bytes(), &parsed.signature)
        .ok()?;
    let claims = json_object(&parsed.claims)?;
    // `RegisteredClaims`: a claim that is there has its type, whether or not it is checked below.
    let text = |name: &str| match claims.get(name) {
        None => Some(None),
        Some(value) => value.as_str().map(Some),
    };
    let time = |name: &str| match claims.get(name) {
        None => Some(None),
        Some(value) => value.as_f64().map(Some),
    };
    text("sub")?;
    text("jti")?;
    let for_us = match claims.get("aud")? {
        Value::String(audience) => audience == expected.audience,
        Value::Array(all) => {
            all.iter().all(Value::is_string) && all.iter().any(|one| one == expected.audience)
        }
        _ => false,
    };
    let typed = parsed
        .header
        .get("typ")
        .and_then(Value::as_str)
        .is_some_and(|typ| media_type(typ) == media_type(expected.typ));
    let now = now_ms.div_euclid(1000) as f64;
    let issued = time("iat")??;
    let live = time("exp")?.is_none_or(|exp| exp > now - CLOCK_TOLERANCE_S)
        && time("nbf")?.is_none_or(|nbf| nbf <= now + CLOCK_TOLERANCE_S)
        && issued <= now + CLOCK_TOLERANCE_S
        && now - issued - CLOCK_TOLERANCE_S <= expected.max_age_s;
    (text("iss")? == Some(expected.issuer) && for_us && typed && live).then_some(claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW_S: i64 = 1_800_000_000;
    const EXPECTED: Expected<'static> = Expected {
        typ: MINT_REQUEST,
        issuer: "https://relay.example",
        audience: "t3-env:one",
        max_age_s: MAX_TOKEN_AGE_S,
    };

    fn claims() -> Value {
        json!({"iss": "https://relay.example", "aud": "t3-env:one", "sub": "user", "jti": "1",
            "iat": NOW_S, "exp": NOW_S + 300})
    }

    fn with(name: &str, value: Value) -> Value {
        let mut claims = claims();
        claims[name] = value;
        claims
    }

    #[test]
    fn only_a_live_token_for_this_purpose_from_this_key_counts() {
        let (private, public) = generate().unwrap();
        let key = SigningKey::from_pem(&private).unwrap();
        let accepts = |token: &str| verify(&public, token, &EXPECTED, NOW_S * 1000).is_some();
        let signed = |claims: Value| key.sign(MINT_REQUEST, &claims);

        assert!(accepts(&signed(claims())));
        assert!(accepts(
            &key.sign("application/T3-Cloud-Mint+jwt", &claims())
        ));
        assert!(accepts(&signed(with(
            "aud",
            json!(["other", "t3-env:one"])
        ))));
        assert!(accepts(&signed(with("exp", json!(NOW_S - 59)))));
        assert!(accepts(&signed(with("iat", json!(NOW_S - 360)))));

        for (name, value) in [
            ("iss", json!("https://other.example")),
            ("aud", json!("t3-env:two")),
            ("aud", json!(["t3-env:one", 1])),
            ("exp", json!(NOW_S - 60)),
            ("exp", json!("soon")),
            ("iat", json!(NOW_S - 361)),
            ("iat", json!(NOW_S + 61)),
            ("iat", Value::Null),
            ("nbf", json!(NOW_S + 61)),
            ("sub", json!(1)),
        ] {
            assert!(
                !accepts(&signed(with(name, value.clone()))),
                "{name} {value}"
            );
        }
        assert!(!accepts(&key.sign(HEALTH_REQUEST, &claims())));

        let (other, _) = generate().unwrap();
        let forged = SigningKey::from_pem(&other).unwrap();
        assert!(!accepts(&forged.sign(MINT_REQUEST, &claims())));
        let token = signed(claims());
        assert!(!accepts(&format!("{token}=")));
        assert!(!accepts(&format!("{token}.")));

        let resign = |header: &str| {
            let body = URL_SAFE_NO_PAD.encode(claims().to_string());
            let input = format!("{}.{body}", URL_SAFE_NO_PAD.encode(header));
            let signature = URL_SAFE_NO_PAD.encode(key.0.sign(input.as_bytes()).as_ref());
            format!("{input}.{signature}")
        };
        assert!(accepts(&resign(
            r#"{"alg":"EdDSA","typ":"t3-cloud-mint+jwt"}"#
        )));
        for header in [
            r#"{"alg":"none","typ":"t3-cloud-mint+jwt"}"#,
            r#"{"alg":"EdDSA"}"#,
            r#"{"alg":"EdDSA","typ":"t3-cloud-mint+jwt","crit":["x"]}"#,
            r#"{"alg":"EdDSA","typ":"t3-cloud-mint+jwt","b64":true}"#,
        ] {
            assert!(!accepts(&resign(header)), "{header}");
        }
    }
}
