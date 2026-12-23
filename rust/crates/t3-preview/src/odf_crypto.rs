//! Password-protected OpenDocument files (`openDocumentEncryption.ts`): each part is encrypted on
//! its own, as the manifest says.

use std::io::Read;

use aes::cipher::{BlockDecrypt, KeyInit, generic_array::GenericArray};
use aes::{Aes128, Aes192, Aes256};
use base64::Engine as _;
use flate2::read::DeflateDecoder;
use hmac::Hmac;
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::archive::Archive;
use crate::protocol::Failure;
use crate::xml::{self, attr, find};

const MAX_BYTES: usize = 50 * 1024 * 1024;
const MAX_XML: usize = 8 * 1024 * 1024;
const MAX_ITERATIONS: u32 = 1_000_000;
const MAX_ROUNDS: u64 = 4_000_000;

#[derive(Clone, Copy)]
enum Hash {
    Sha1,
    Sha256,
}

impl Hash {
    fn of(self, bytes: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha1 => Sha1::digest(bytes).to_vec(),
            Self::Sha256 => Sha256::digest(bytes).to_vec(),
        }
    }
}

struct Part {
    path: String,
    size: usize,
    iterations: u32,
    key: usize,
    vector: Vec<u8>,
    salt: Vec<u8>,
    checksum: Vec<u8>,
    start: Hash,
    check: Hash,
}

fn parts(archive: &Archive) -> Result<Vec<Part>, Failure> {
    let Some(source) = archive.file("META-INF/manifest.xml").transpose()? else {
        return Ok(Vec::new());
    };
    let source = xml::decode(&source)?;
    let document = xml::parse(&source)?;
    let mut parts = Vec::new();
    for entry in find(document.root(), ("manifest", "file-entry"), None) {
        let child = |node, name| find(node, ("manifest", name), None).into_iter().next();
        let Some(data) = child(entry, "encryption-data") else {
            continue;
        };
        let unsupported = || Failure::EncryptionUnsupported;
        let invalid = || Failure::OfficeInvalid;
        let cipher = child(data, "algorithm").ok_or_else(unsupported)?;
        let derivation = child(data, "key-derivation").ok_or_else(unsupported)?;
        let start = child(data, "start-key-generation")
            .and_then(|start| attr(start, "manifest:start-key-generation-name"));
        let key = match attr(cipher, "manifest:algorithm-name") {
            Some("http://www.w3.org/2001/04/xmlenc#aes128-cbc") => 16,
            Some("http://www.w3.org/2001/04/xmlenc#aes192-cbc") => 24,
            Some("http://www.w3.org/2001/04/xmlenc#aes256-cbc") => 32,
            _ => return Err(unsupported()),
        };
        let own = |name: &str| {
            let name = name.strip_prefix("urn:oasis:names:tc:opendocument:xmlns:manifest:1.0#");
            name.map(str::to_owned)
        };
        let derived = attr(derivation, "manifest:key-derivation-name").unwrap_or_default();
        if derived != "PBKDF2" && own(derived).as_deref() != Some("pbkdf2") {
            return Err(unsupported());
        }
        let start = match start {
            None | Some("" | "SHA1" | "http://www.w3.org/2000/09/xmldsig#sha1") => Hash::Sha1,
            Some(
                "http://www.w3.org/2000/09/xmldsig#sha256"
                | "http://www.w3.org/2001/04/xmlenc#sha256",
            ) => Hash::Sha256,
            Some(_) => return Err(unsupported()),
        };
        let check = attr(data, "manifest:checksum-type").unwrap_or_default();
        let check = match (check, own(check).as_deref()) {
            ("SHA1/1K", _) | (_, Some("sha1-1k")) => Hash::Sha1,
            (_, Some("sha256-1k")) => Hash::Sha256,
            _ => return Err(unsupported()),
        };
        let bytes = |value: Option<&str>| {
            let value = value.filter(|value| !value.is_empty())?;
            let engine = base64::engine::general_purpose::STANDARD;
            engine.decode(value.trim()).ok()
        };
        let number = |node, name| attr(node, name).and_then(|value| value.trim().parse().ok());
        parts.push(Part {
            path: attr(entry, "manifest:full-path")
                .ok_or_else(invalid)?
                .into(),
            size: number(entry, "manifest:size").ok_or_else(invalid)? as usize,
            iterations: number(derivation, "manifest:iteration-count")
                .filter(|count| *count > 0)
                .ok_or_else(invalid)?,
            key,
            vector: bytes(attr(cipher, "manifest:initialisation-vector")).ok_or_else(invalid)?,
            salt: bytes(attr(derivation, "manifest:salt")).ok_or_else(invalid)?,
            checksum: bytes(attr(data, "manifest:checksum")).ok_or_else(invalid)?,
            start,
            check,
        });
    }
    if parts.iter().any(|part| part.path == "encrypted-package") {
        return Err(Failure::EncryptionUnsupported);
    }
    Ok(parts)
}

pub fn is_locked(archive: &Archive) -> Result<bool, Failure> {
    parts(archive).map(|parts| !parts.is_empty())
}

/// Whether the password fits; the parts are then readable.
pub fn unlock(archive: &mut Archive, password: &str) -> Result<bool, Failure> {
    let parts = parts(archive)?;
    let rounds = |part: &Part| u64::from(part.iterations) * part.key.div_ceil(20) as u64;
    if parts.iter().map(rounds).sum::<u64>() > MAX_ROUNDS
        || parts.iter().any(|part| part.iterations > MAX_ITERATIONS)
    {
        return Err(Failure::OfficeDecryptionLimit);
    }
    let total = parts
        .iter()
        .fold(0, |sum: usize, part| sum.saturating_add(part.size));
    let long =
        |part: &Part| part.path.to_ascii_lowercase().ends_with(".xml") && part.size > MAX_XML;
    if total > MAX_BYTES || parts.iter().any(long) {
        return Err(Failure::OfficeTooLargeExpanded);
    }
    for part in parts {
        let encrypted = archive.file(&part.path).ok_or(Failure::OfficeInvalid)??;
        let Some(packed) = decrypt(&part, encrypted, password)? else {
            return Ok(false);
        };
        let mut plain = Vec::with_capacity(part.size);
        DeflateDecoder::new(packed.as_slice())
            .take(part.size as u64 + 1)
            .read_to_end(&mut plain)
            .map_err(|_| Failure::OfficeInvalid)?;
        if plain.len() != part.size {
            return Err(Failure::OfficeInvalid);
        }
        archive.replace(part.path, &plain);
    }
    Ok(true)
}

/// A part's packed bytes, or `None` when the password does not fit.
fn decrypt(part: &Part, mut data: Vec<u8>, password: &str) -> Result<Option<Vec<u8>>, Failure> {
    let invalid = |_| Failure::OfficeInvalid;
    let vector: [u8; 16] = part
        .vector
        .as_slice()
        .try_into()
        .map_err(|_| Failure::OfficeInvalid)?;
    if data.is_empty() || !data.len().is_multiple_of(16) || part.salt.len() > 64 {
        return Err(Failure::OfficeInvalid);
    }
    let mut key = vec![0; part.key];
    let start = part.start.of(password.as_bytes());
    pbkdf2::pbkdf2::<Hmac<Sha1>>(&start, &part.salt, part.iterations, &mut key).map_err(invalid)?;
    let wrong = |_| Failure::OfficeInvalid;
    match part.key {
        16 => chain(
            &Aes128::new_from_slice(&key).map_err(wrong)?,
            vector,
            &mut data,
        ),
        24 => chain(
            &Aes192::new_from_slice(&key).map_err(wrong)?,
            vector,
            &mut data,
        ),
        _ => chain(
            &Aes256::new_from_slice(&key).map_err(wrong)?,
            vector,
            &mut data,
        ),
    }
    let padding = usize::from(data.last().copied().unwrap_or_default());
    if !(1..=16).contains(&padding) {
        return Ok(None);
    }
    data.truncate(data.len() - padding);
    let start = &data[..data.len().min(1024)];
    let fits = part.check.of(start) == part.checksum;
    Ok(fits.then_some(data))
}

/// Cipher block chaining.
fn chain(
    cipher: &impl BlockDecrypt<BlockSize = aes::cipher::consts::U16>,
    mut before: [u8; 16],
    data: &mut [u8],
) {
    for block in data.as_chunks_mut::<16>().0 {
        let encrypted = *block;
        let mut plain = GenericArray::from(encrypted);
        cipher.decrypt_block(&mut plain);
        for ((byte, plain), before) in block.iter_mut().zip(plain).zip(before) {
            *byte = plain ^ before;
        }
        before = encrypted;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlocks_only_with_its_password() {
        // Made with the web's own cipher and checksum choices: `odf_crypto` of a fixture.
        let bytes = include_bytes!("../tests/locked.odt");
        let open = || Archive::package(bytes.to_vec(), 100).expect("an archive");
        let mut archive = open();
        assert_eq!(is_locked(&archive), Ok(true));
        assert_eq!(unlock(&mut archive, "wrong"), Ok(false));
        let mut archive = open();
        assert_eq!(unlock(&mut archive, "open me"), Ok(true));
        let content = archive
            .file("content.xml")
            .expect("content")
            .expect("bytes");
        assert!(content.starts_with(b"<"));
    }
}
