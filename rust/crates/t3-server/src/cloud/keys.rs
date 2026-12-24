//! The environment's Ed25519 relay key (`cloud/environmentKeys.ts`), one per T3 home. Either
//! server makes it on its first start, and the other goes on using it.

use std::io;
use std::sync::OnceLock;

use serde_json::{Value, json};

use super::jwt::{self, SigningKey};
use crate::secrets::SecretStore;

const KEY_PAIR: &str = "cloud-link-ed25519-key-pair";
const LEGACY_PRIVATE_KEY: &str = "cloud-link-ed25519-private-key";
const LEGACY_PUBLIC_KEY: &str = "cloud-link-ed25519-public-key";

/// `EnvironmentSigningKey`: loaded at startup, parsed on first use, so a damaged key fails
/// T3 Connect and not the server.
pub struct EnvironmentKey {
    private_pem: String,
    /// SPKI PEM, as relays and linked clients receive it.
    pub public_pem: String,
    parsed: OnceLock<Option<SigningKey>>,
}

impl EnvironmentKey {
    fn new((private_pem, public_pem): (String, String)) -> Self {
        Self {
            private_pem,
            public_pem,
            parsed: OnceLock::new(),
        }
    }

    pub fn load_or_create(secrets: &SecretStore) -> io::Result<Self> {
        if let Some(pair) = read(secrets)? {
            return Ok(Self::new(pair));
        }
        let text = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).into_owned();
        let legacy = secrets
            .get(LEGACY_PRIVATE_KEY)?
            .zip(secrets.get(LEGACY_PUBLIC_KEY)?);
        let pair = match legacy {
            Some((private, public)) => (text(private), text(public)),
            None => jwt::generate()?,
        };
        let stored = json!({"privateKey": pair.0, "publicKey": pair.1}).to_string();
        match secrets.create(KEY_PAIR, stored.as_bytes()) {
            Ok(()) => Ok(Self::new(pair)),
            // Another process won the race: its key is the environment's.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read(secrets)?
                .map(Self::new)
                .ok_or_else(|| io::Error::other("environment signing key pair disappeared")),
            Err(error) => Err(error),
        }
    }

    /// The signed token, or `None` when the stored key is damaged.
    /// `hostKeyThumbprint`: the SHA-256 of the public key's DER bytes.
    pub fn thumbprint(&self) -> Option<String> {
        use base64::Engine as _;
        use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
        use sha2::Digest as _;
        let body: String = self
            .public_pem
            .replace("-----BEGIN PUBLIC KEY-----", "")
            .replace("-----END PUBLIC KEY-----", "")
            .split_whitespace()
            .collect();
        let der = STANDARD.decode(body).ok().filter(|der| !der.is_empty())?;
        Some(URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(der)))
    }

    pub fn sign(&self, typ: &str, claims: &Value) -> Option<String> {
        self.parsed
            .get_or_init(|| SigningKey::from_pem(&self.private_pem))
            .as_ref()
            .map(|key| key.sign(typ, claims))
    }
}

fn read(secrets: &SecretStore) -> io::Result<Option<(String, String)>> {
    let Some(bytes) = secrets.get(KEY_PAIR)? else {
        return Ok(None);
    };
    // The bytes are key material: an error must not quote them.
    let damaged = || io::Error::other("environment signing key pair is not readable");
    let pair: Value = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
    let text = |name: &str| pair[name].as_str().map(str::to_owned).ok_or_else(damaged);
    Ok(Some((text("privateKey")?, text("publicKey")?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_keeps_one_key_and_takes_over_the_older_pair_of_files() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = SecretStore::new(dir.path().join("secrets"));
        let (private, public) = jwt::generate().unwrap();
        secrets.set(LEGACY_PRIVATE_KEY, private.as_bytes()).unwrap();
        secrets.set(LEGACY_PUBLIC_KEY, public.as_bytes()).unwrap();
        let first = EnvironmentKey::load_or_create(&secrets).unwrap();
        assert_eq!(first.public_pem, public);
        secrets.remove(LEGACY_PRIVATE_KEY).unwrap();
        let again = EnvironmentKey::load_or_create(&secrets).unwrap();
        assert_eq!(again.public_pem, public);
        assert!(again.sign("x", &json!({})).is_some());
    }
}
