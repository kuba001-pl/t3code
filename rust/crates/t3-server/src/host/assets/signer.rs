//! `AssetSigner` (`apps/server/src/assets/AssetSigner.ts`, `auth/PayloadSigner.ts`): HMAC-SHA256
//! over the UTF-8 payload, unpadded base64url, keyed by the `asset-access-signing-key` server
//! secret, which the Node server reads from the same store.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::alphabet::URL_SAFE;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use hmac::{Hmac, Mac};
use sha2::Sha256;

const SECRET_NAME: &str = "asset-access-signing-key";

/// Encodes unpadded; decodes with or without padding, as Effect's `Base64Url` does.
pub const BASE64URL: GeneralPurpose = GeneralPurpose::new(
    &URL_SAFE,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

static KEYS: Mutex<Option<HashMap<PathBuf, Arc<Vec<u8>>>>> = Mutex::new(None);

/// The signing key for a secrets directory, loaded (or created) on first use.
pub fn load_key(secrets_dir: &Path) -> std::io::Result<Arc<Vec<u8>>> {
    let mut keys = KEYS.lock().expect("asset keys");
    let keys = keys.get_or_insert_with(HashMap::new);
    if let Some(key) = keys.get(secrets_dir) {
        return Ok(key.clone());
    }
    let key = Arc::new(
        crate::secrets::SecretStore::new(secrets_dir.to_path_buf())
            .get_or_create_random(SECRET_NAME, 32)?,
    );
    keys.insert(secrets_dir.to_path_buf(), key.clone());
    Ok(key)
}

fn mac(key: &[u8]) -> Hmac<Sha256> {
    Hmac::<Sha256>::new_from_slice(key).expect("hmac accepts any key length")
}

pub fn sign(key: &[u8], payload: &str) -> String {
    let mut mac = mac(key);
    mac.update(payload.as_bytes());
    BASE64URL.encode(mac.finalize().into_bytes())
}

/// Only the canonical unpadded encoding of the right tag verifies.
pub fn verify(key: &[u8], payload: &str, signature: &str) -> bool {
    let Ok(tag) = BASE64URL.decode(signature) else {
        return false;
    };
    if BASE64URL.encode(&tag) != signature {
        return false;
    }
    let mut mac = mac(key);
    mac.update(payload.as_bytes());
    mac.verify_slice(&tag).is_ok()
}

pub fn encode_payload(json: &str) -> String {
    BASE64URL.encode(json.as_bytes())
}

pub fn decode_payload(encoded: &str) -> Option<String> {
    String::from_utf8(BASE64URL.decode(encoded).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_and_verifies_only_the_canonical_signature() {
        let key = b"0123456789abcdef0123456789abcdef";
        let payload = encode_payload(r#"{"version":1}"#);
        let signature = sign(key, &payload);
        assert!(!signature.contains('='));
        assert!(verify(key, &payload, &signature));
        assert!(!verify(key, &payload, &format!("{signature}=")));
        assert!(!verify(b"another key", &payload, &signature));
        assert!(!verify(
            key,
            &encode_payload(r#"{"version":2}"#),
            &signature
        ));
        let mut tampered = signature.clone().into_bytes();
        tampered[0] = if tampered[0] == b'A' { b'B' } else { b'A' };
        assert!(!verify(
            key,
            &payload,
            &String::from_utf8(tampered).unwrap()
        ));
        assert_eq!(
            decode_payload(&payload).as_deref(),
            Some(r#"{"version":1}"#)
        );
    }
}
