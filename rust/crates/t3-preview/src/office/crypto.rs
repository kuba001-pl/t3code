//! Office files saved with a password (`officeEncryptedStreams.ts`, `officeEncryption.ts`): the
//! encrypted ZIP and its description are two streams of a compound file.

use std::collections::HashSet;

use aes::cipher::{BlockDecrypt, KeyInit, generic_array::GenericArray};
use aes::{Aes128, Aes192, Aes256};
use base64::Engine as _;
use hmac::{Mac, SimpleHmac};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};

use crate::binary::{le16, le32, le64};
use crate::protocol::Failure;
use crate::xml;

const INVALID: Failure = Failure::OfficeInvalid;
const UNSUPPORTED: Failure = Failure::EncryptionUnsupported;
const END_OF_CHAIN: u32 = 0xffff_fffe;
const NOTHING: u32 = 0xffff_ffff;
const MAX_DIRECTORY: usize = 1024 * 1024;
const MAX_INFO: usize = 64 * 1024;
const MAX_ROUNDS: u32 = 1_000_000;
/// The package is encrypted in pieces of this size.
const PIECE: usize = 4096;

pub fn is_compound(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1])
}

pub struct Streams {
    info: Vec<u8>,
    package: Vec<u8>,
}

struct Compound<'a> {
    bytes: &'a [u8],
    sector: usize,
    count: usize,
    /// The sectors that hold the table of chains.
    table: Vec<u32>,
    used: HashSet<u32>,
}

impl<'a> Compound<'a> {
    /// A sector, which only one stream may hold.
    fn take(&mut self, id: u32) -> Result<&'a [u8], Failure> {
        let at = id as usize;
        if at >= self.count || !self.used.insert(id) {
            return Err(INVALID);
        }
        let start = (at + 1) * self.sector;
        self.bytes.get(start..start + self.sector).ok_or(INVALID)
    }

    fn after(&self, id: u32) -> Result<u32, Failure> {
        let per_sector = self.sector / 4;
        let table = *self.table.get(id as usize / per_sector).ok_or(INVALID)?;
        let start = (table as usize + 1) * self.sector;
        le32(self.bytes, start + id as usize % per_sector * 4).ok_or(INVALID)
    }

    fn chain(&mut self, start: u32, most: usize, size: Option<usize>) -> Result<Vec<u8>, Failure> {
        let mut data = Vec::new();
        let mut id = start;
        while id != END_OF_CHAIN {
            if data.len() >= most.next_multiple_of(self.sector) {
                return Err(INVALID);
            }
            data.extend(self.take(id)?);
            id = self.after(id)?;
        }
        if let Some(size) = size {
            if data.len() != size.next_multiple_of(self.sector) {
                return Err(INVALID);
            }
            data.truncate(size);
        }
        Ok(data)
    }
}

#[derive(Clone, Copy)]
struct Entry {
    start: u32,
    size: usize,
}

pub fn streams(bytes: &[u8]) -> Result<Streams, Failure> {
    let short = |at| le16(bytes, at).ok_or(INVALID);
    let long = |at| le32(bytes, at).ok_or(INVALID);
    let (version, shift) = (short(26)?, short(30)?);
    if bytes.len() < 512
        || short(28)? != 0xfffe
        || short(32)? != 6
        || long(56)? != 4096
        || !matches!((version, shift), (3, 9) | (4, 12))
    {
        return Err(INVALID);
    }
    let sector = 1_usize << shift;
    if !bytes.len().is_multiple_of(sector) || bytes.len() < 2 * sector {
        return Err(INVALID);
    }
    let mut file = Compound {
        bytes,
        sector,
        count: bytes.len() / sector - 1,
        table: Vec::new(),
        used: HashSet::new(),
    };
    let (tables, more) = (long(44)? as usize, long(72)? as usize);
    if tables > file.count || more > file.count {
        return Err(INVALID);
    }
    for index in 0..tables.min(109) {
        let id = long(76 + index * 4)?;
        file.take(id)?;
        file.table.push(id);
    }
    let mut next = long(68)?;
    for _ in 0..more {
        let list = file.take(next)?;
        for at in (0..sector - 4).step_by(4) {
            if file.table.len() == tables {
                break;
            }
            let id = le32(list, at).ok_or(INVALID)?;
            file.take(id)?;
            file.table.push(id);
        }
        next = le32(list, sector - 4).ok_or(INVALID)?;
    }
    if file.table.len() != tables {
        return Err(INVALID);
    }

    let directory = file.chain(long(48)?, MAX_DIRECTORY, None)?;
    let entry = |index: u32| -> Result<(&[u8], Entry), Failure> {
        let start = (index as usize).checked_mul(128).ok_or(INVALID)?;
        let record = directory.get(start..start + 128).ok_or(INVALID)?;
        // [MS-CFB] 2.6.1: version 3 leaves the upper half of a size undefined.
        let size = if version == 3 {
            le32(record, 120).map(u64::from)
        } else {
            le64(record, 120)
        };
        let entry = Entry {
            start: le32(record, 116).ok_or(INVALID)?,
            size: usize::try_from(size.ok_or(INVALID)?).map_err(|_| INVALID)?,
        };
        Ok((record, entry))
    };
    let (record, root) = entry(0)?;
    if record[66] != 5 {
        return Err(INVALID);
    }
    let mut pending = vec![le32(record, 76).ok_or(INVALID)?];
    let mut seen = HashSet::new();
    let (mut info, mut package) = (None, None);
    while let Some(index) = pending.pop() {
        if index == NOTHING {
            continue;
        }
        if !seen.insert(index) {
            return Err(INVALID);
        }
        let (record, found) = entry(index)?;
        let length = usize::from(le16(record, 64).ok_or(INVALID)?);
        if !(2..=64).contains(&length) || !length.is_multiple_of(2) {
            return Err(INVALID);
        }
        let name = record[..length - 2].as_chunks::<2>().0.iter();
        let name =
            String::from_utf16_lossy(&name.map(|c| u16::from_le_bytes(*c)).collect::<Vec<_>>());
        let slot = match name.as_str() {
            "EncryptionInfo" if record[66] == 2 => Some(&mut info),
            "EncryptedPackage" if record[66] == 2 => Some(&mut package),
            _ => None,
        };
        if let Some(slot) = slot
            && slot.replace(found).is_some()
        {
            return Err(INVALID);
        }
        pending.extend([le32(record, 68), le32(record, 72)].into_iter().flatten());
    }
    let (Some(info), Some(package)) = (info, package) else {
        return Err(Failure::OfficeNotOpenXml);
    };
    if !(8..=MAX_INFO).contains(&info.size) || !(24..=bytes.len()).contains(&package.size) {
        return Err(INVALID);
    }

    // Short streams share the root's own.
    let mut small: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut taken = HashSet::new();
    let small_table = (long(60)?, long(64)? as usize);
    let mut read = |stream: Entry| -> Result<Vec<u8>, Failure> {
        if stream.size >= 4096 {
            return file.chain(stream.start, stream.size, Some(stream.size));
        }
        if small.is_none() {
            let content = file.chain(root.start, root.size.min(bytes.len()), Some(root.size))?;
            let size = small_table.1.checked_mul(sector).ok_or(INVALID)?;
            let table = file.chain(small_table.0, bytes.len(), Some(size))?;
            small = Some((content, table));
        }
        let (content, table) = small.as_ref().ok_or(INVALID)?;
        let mut out = Vec::with_capacity(stream.size);
        let mut id = stream.start;
        while out.len() < stream.size {
            let start = (id as usize).checked_mul(64).ok_or(INVALID)?;
            let piece = content.get(start..start + 64).ok_or(INVALID)?;
            if !taken.insert(id) {
                return Err(INVALID);
            }
            out.extend(&piece[..(stream.size - out.len()).min(64)]);
            id = le32(table, id as usize * 4).ok_or(INVALID)?;
        }
        if id != END_OF_CHAIN {
            return Err(INVALID);
        }
        Ok(out)
    };
    Ok(Streams {
        info: read(info)?,
        package: read(package)?,
    })
}

#[derive(Clone, Copy)]
enum Hash {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    fn of(self, parts: &[&[u8]]) -> Vec<u8> {
        fn digest<D: Digest>(parts: &[&[u8]]) -> Vec<u8> {
            let mut hash = D::new();
            for part in parts {
                hash.update(part);
            }
            hash.finalize().to_vec()
        }
        match self {
            Self::Sha1 => digest::<Sha1>(parts),
            Self::Sha256 => digest::<Sha256>(parts),
            Self::Sha384 => digest::<Sha384>(parts),
            Self::Sha512 => digest::<Sha512>(parts),
        }
    }

    fn signed(self, key: &[u8], content: &[u8]) -> Result<Vec<u8>, Failure> {
        macro_rules! sign {
            ($hash:ty) => {{
                let mut mac =
                    <SimpleHmac<$hash> as Mac>::new_from_slice(key).map_err(|_| INVALID)?;
                mac.update(content);
                mac.finalize().into_bytes().to_vec()
            }};
        }
        Ok(match self {
            Self::Sha1 => sign!(Sha1),
            Self::Sha256 => sign!(Sha256),
            Self::Sha384 => sign!(Sha384),
            Self::Sha512 => sign!(Sha512),
        })
    }

    /// The password's hash, hashed again `rounds` times with a counter in front.
    fn password(self, salt: &[u8], password: &str, rounds: u32) -> Vec<u8> {
        let password: Vec<u8> = password.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut hash = self.of(&[salt, &password]);
        for round in 0..rounds {
            hash = self.of(&[&round.to_le_bytes(), &hash]);
        }
        hash
    }
}

fn padded(mut bytes: Vec<u8>, length: usize) -> Vec<u8> {
    bytes.resize(length, 0x36);
    bytes
}

/// AES on whole blocks; each is mixed with the one before it when there is a first one.
fn decipher(key: &[u8], vector: Option<&[u8]>, content: &[u8]) -> Result<Vec<u8>, Failure> {
    fn run<C: BlockDecrypt + KeyInit>(
        key: &[u8],
        vector: Option<&[u8]>,
        content: &[u8],
    ) -> Result<Vec<u8>, Failure> {
        let cipher = C::new_from_slice(key).map_err(|_| INVALID)?;
        let mut out = content.to_vec();
        let mut before = vector;
        for (at, block) in out.as_chunks_mut::<16>().0.iter_mut().enumerate() {
            cipher.decrypt_block(GenericArray::from_mut_slice(block));
            if let Some(mixed) = before {
                for (byte, mixed) in block.iter_mut().zip(mixed) {
                    *byte ^= mixed;
                }
                before = Some(&content[at * 16..at * 16 + 16]);
            }
        }
        Ok(out)
    }
    if !content.len().is_multiple_of(16) || vector.is_some_and(|vector| vector.len() != 16) {
        return Err(INVALID);
    }
    match key.len() {
        16 => run::<Aes128>(key, vector, content),
        24 => run::<Aes192>(key, vector, content),
        32 => run::<Aes256>(key, vector, content),
        _ => Err(UNSUPPORTED),
    }
}

/// The unlocked file, or `None` when the password does not fit. Without a password it only
/// tells whether this encryption is one the preview knows.
pub fn decrypt(streams: &Streams, password: Option<&str>) -> Result<Option<Vec<u8>>, Failure> {
    let Streams { info, package } = streams;
    let size = le64(package, 0).and_then(|size| usize::try_from(size).ok());
    let size = size
        .filter(|size| *size >= 22 && size.checked_next_multiple_of(16) == Some(package.len() - 8));
    let size = size.ok_or(INVALID)?;
    match (le16(info, 0), le16(info, 2)) {
        (Some(4), Some(4)) => agile(info, package, size, password),
        (Some(2..=4), Some(2)) => standard(info, package, size, password),
        _ => Err(UNSUPPORTED),
    }
}

struct Settings {
    hash: Hash,
    key: usize,
    salt: Vec<u8>,
}

fn encoded(node: roxmltree::Node, name: &str) -> Result<Vec<u8>, Failure> {
    let value = node.attribute(name).filter(|value| !value.is_empty());
    let engine = base64::engine::general_purpose::STANDARD;
    engine.decode(value.ok_or(INVALID)?).map_err(|_| INVALID)
}

fn settings(node: roxmltree::Node) -> Result<Settings, Failure> {
    let number = |name| {
        node.attribute(name)
            .and_then(|value| value.parse::<usize>().ok())
    };
    let hash = match node.attribute("hashAlgorithm") {
        Some("SHA1") => Hash::Sha1,
        Some("SHA256") => Hash::Sha256,
        Some("SHA384") => Hash::Sha384,
        Some("SHA512") => Hash::Sha512,
        _ => return Err(UNSUPPORTED),
    };
    let key = number("keyBits").unwrap_or(0) / 8;
    if node.attribute("cipherAlgorithm") != Some("AES")
        || node.attribute("cipherChaining") != Some("ChainingModeCBC")
        || number("blockSize") != Some(16)
        || !matches!(key, 16 | 24 | 32)
    {
        return Err(UNSUPPORTED);
    }
    let salt = encoded(node, "saltValue")?;
    if Some(salt.len()) != number("saltSize") || salt.is_empty() || salt.len() > 64 {
        return Err(INVALID);
    }
    Ok(Settings { hash, key, salt })
}

fn agile(
    info: &[u8],
    package: &[u8],
    size: usize,
    password: Option<&str>,
) -> Result<Option<Vec<u8>>, Failure> {
    const ENCRYPTION: &str = "http://schemas.microsoft.com/office/2006/encryption";
    const PASSWORD: &str = "http://schemas.microsoft.com/office/2006/keyEncryptor/password";
    let source = String::from_utf8_lossy(info.get(8..).ok_or(INVALID)?);
    let document = xml::parse(&source).map_err(|_| INVALID)?;
    let find = |space, name| {
        document
            .descendants()
            .find(|node| node.has_tag_name((space, name)))
    };
    let data = settings(find(ENCRYPTION, "keyData").ok_or(INVALID)?)?;
    let key_node = find(PASSWORD, "encryptedKey").ok_or(UNSUPPORTED)?;
    let key = settings(key_node)?;
    let rounds = key_node
        .attribute("spinCount")
        .and_then(|count| count.parse().ok());
    let rounds = rounds
        .filter(|count| *count <= MAX_ROUNDS)
        .ok_or(UNSUPPORTED)?;
    let Some(password) = password else {
        return Ok(None);
    };

    let secret = key.hash.password(&key.salt, password, rounds);
    let vector = padded(key.salt.clone(), 16);
    let value = |name, purpose: [u8; 8]| {
        let derived = padded(key.hash.of(&[&secret, &purpose]), key.key);
        decipher(&derived, Some(&vector), &encoded(key_node, name)?)
    };
    let verifier = value(
        "encryptedVerifierHashInput",
        [0xfe, 0xa7, 0xd2, 0x76, 0x3b, 0x4b, 0x9e, 0x79],
    )?;
    let expected = value(
        "encryptedVerifierHashValue",
        [0xd7, 0xaa, 0x0f, 0x6d, 0x30, 0x61, 0x34, 0x4e],
    )?;
    let verifier = &verifier[..verifier.len().min(key.salt.len())];
    if !expected.starts_with(&key.hash.of(&[verifier])) {
        return Ok(None);
    }
    let mut data_key = value(
        "encryptedKeyValue",
        [0x14, 0x6e, 0x0b, 0xe7, 0xab, 0xac, 0xd0, 0xd6],
    )?;
    data_key.truncate(data.key);
    let open = |block: &[u8], content: &[u8]| {
        let vector = padded(data.hash.of(&[&data.salt, block]), 16);
        decipher(&data_key, Some(&vector), content)
    };
    if let Some(integrity) = find(ENCRYPTION, "dataIntegrity") {
        let length = data.hash.of(&[]).len();
        let mut key = open(
            &[0x5f, 0xb2, 0xad, 0x01, 0x0c, 0xb9, 0xe1, 0xf6],
            &encoded(integrity, "encryptedHmacKey")?,
        )?;
        key.truncate(length);
        let digest = open(
            &[0xa0, 0x67, 0x7f, 0x02, 0xb2, 0x2c, 0x84, 0x33],
            &encoded(integrity, "encryptedHmacValue")?,
        )?;
        if !digest.starts_with(&data.hash.signed(&key, package)?) {
            return Err(INVALID);
        }
    }
    let mut out = Vec::with_capacity(package.len());
    for (index, piece) in package[8..].chunks(PIECE).enumerate() {
        let index = u32::try_from(index).map_err(|_| INVALID)?;
        out.extend(open(&index.to_le_bytes(), piece)?);
    }
    out.truncate(size);
    Ok(Some(out))
}

fn standard(
    info: &[u8],
    package: &[u8],
    size: usize,
    password: Option<&str>,
) -> Result<Option<Vec<u8>>, Failure> {
    let long = |at| le32(info, at).ok_or(INVALID);
    let bits = long(28)?;
    let algorithm = match bits {
        128 => 0x660e,
        192 => 0x660f,
        256 => 0x6610,
        _ => return Err(UNSUPPORTED),
    };
    if long(20)? != algorithm || long(24)? != 0x8004 {
        return Err(UNSUPPORTED);
    }
    let verifier = 12_usize.saturating_add(long(8)? as usize);
    if verifier < 44 || long(verifier)? != 16 || long(verifier + 36)? != 20 {
        return Err(INVALID);
    }
    let field = |from: usize, to: usize| info.get(verifier + from..verifier + to).ok_or(INVALID);
    let (salt, proof, digest) = (field(4, 20)?, field(20, 36)?, field(40, 72)?);
    let Some(password) = password else {
        return Ok(None);
    };
    let secret = Hash::Sha1.password(salt, password, 50_000);
    let hash = Hash::Sha1.of(&[&secret, &0_u32.to_le_bytes()]);
    let mut key = Vec::with_capacity(40);
    for fill in [0x36_u8, 0x5c] {
        let mut block = [fill; 64];
        for (byte, value) in block.iter_mut().zip(&hash) {
            *byte ^= value;
        }
        key.extend(Hash::Sha1.of(&[&block]));
    }
    key.truncate(bits as usize / 8);
    let proof = decipher(&key, None, proof)?;
    if !decipher(&key, None, digest)?.starts_with(&Hash::Sha1.of(&[&proof])) {
        return Ok(None);
    }
    let mut out = decipher(&key, None, &package[8..])?;
    out.truncate(size);
    Ok(Some(out))
}
