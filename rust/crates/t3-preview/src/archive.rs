//! ZIP, TAR and gzip files (`binaryPreview.worker.ts`, `boundedZip.ts`): their entries, and one
//! entry's bytes at a time. Sizes a file declares are checked before anything is expanded.

use std::collections::HashMap;
use std::io::Read;
use std::ops::Range;

use flate2::read::{DeflateDecoder, MultiGzDecoder};

use crate::binary::{le16, le32, le64};
use crate::protocol::{ArchiveEntry, Failure, Reply, Request};
use crate::zip_crypto::Encryption;
use crate::{Answer, Document, Opened};

const MAX_BYTES: u64 = 50 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 10 * 1024 * 1024;
const MAX_ENTRIES: usize = 2048;
/// The parts of an ebook.
pub const MAX_BOOK_ENTRIES: usize = 8192;
const MAX_RATIO: u64 = 200;
const MAX_NAME: usize = 1024;

enum Stored {
    /// Bytes of the opened file, or of the expanded TAR.
    Plain(Range<usize>),
    Zip(ZipFile),
}

struct ZipFile {
    data: Range<usize>,
    size: u64,
    crc: u32,
    method: u16,
    encryption: Option<Encryption>,
}

pub struct Archive {
    bytes: Vec<u8>,
    files: HashMap<String, Stored>,
    /// The entries of a ZIP that waits for its password.
    locked: Option<Vec<ArchiveEntry>>,
    password: Vec<u8>,
    most: usize,
    /// What a ZIP's entries may hold together.
    within: u64,
}

pub fn open(name: &str, bytes: Vec<u8>) -> Opened {
    let original = name;
    let name = name.to_ascii_lowercase();
    let zip = [".zip", ".jar"].iter().any(|end| name.ends_with(end))
        || bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06");
    let gzip =
        [".gz", ".tgz"].iter().any(|end| name.ends_with(end)) || bytes.starts_with(&[0x1f, 0x8b]);
    let mut archive = Archive {
        bytes,
        files: HashMap::new(),
        locked: None,
        password: Vec::new(),
        most: MAX_ENTRIES,
        within: MAX_BYTES,
    };
    let entries = if zip {
        let entries = archive.read_zip()?;
        let locked = |file: &Stored| matches!(file, Stored::Zip(file) if file.encryption.is_some());
        if archive.files.values().any(locked) {
            archive.locked = Some(entries);
            let reply = Reply::Password { incorrect: false };
            return Ok((Box::new(archive), reply, Vec::new()));
        }
        entries
    } else if gzip {
        archive.bytes = expand_gzip(&archive.bytes)?;
        let inner = name.strip_suffix(".gz").unwrap_or(&name);
        let tar = name.ends_with(".tgz")
            || inner.ends_with(".tar")
            || starts_with_tar_header(&archive.bytes);
        if tar {
            archive.read_tar()?
        } else {
            let size = archive.bytes.len();
            let path = match &original[..inner.len()] {
                "" => "contents",
                path => path,
            };
            archive.files.insert(path.into(), Stored::Plain(0..size));
            vec![ArchiveEntry {
                path: path.into(),
                size: size as u64,
                modified: None,
                wall_clock: false,
                directory: false,
            }]
        }
    } else {
        archive.read_tar()?
    };
    Ok((Box::new(archive), Reply::Archive { entries }, Vec::new()))
}

impl Archive {
    /// A document that is a ZIP file of parts.
    pub fn package(bytes: Vec<u8>, most: usize) -> Result<Self, Failure> {
        Self::package_within(bytes, most, MAX_BYTES)
    }

    pub fn package_within(bytes: Vec<u8>, most: usize, within: u64) -> Result<Self, Failure> {
        let mut archive = Self {
            bytes,
            files: HashMap::new(),
            locked: None,
            password: Vec::new(),
            most,
            within,
        };
        archive.read_zip()?;
        Ok(archive)
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Parts that are already unpacked.
    #[cfg(test)]
    pub fn of(parts: &[(&str, &str)]) -> Self {
        let mut bytes = Vec::new();
        let mut files = HashMap::new();
        for (path, content) in parts {
            let start = bytes.len();
            bytes.extend(content.as_bytes());
            files.insert((*path).to_owned(), Stored::Plain(start..bytes.len()));
        }
        Self {
            bytes,
            files,
            locked: None,
            password: Vec::new(),
            most: MAX_ENTRIES,
            within: MAX_BYTES,
        }
    }

    pub fn is_locked(&self) -> bool {
        let locked = |file: &Stored| matches!(file, Stored::Zip(file) if file.encryption.is_some());
        self.files.values().any(locked)
    }

    pub fn has(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    /// Whether the password opens what is encrypted.
    pub fn unlock(&mut self, password: &str) -> Result<bool, Failure> {
        self.password = password.as_bytes().to_vec();
        self.password_opens()
    }

    /// Puts other bytes in a part's place.
    pub fn replace(&mut self, path: String, content: &[u8]) {
        let start = self.bytes.len();
        self.bytes.extend(content);
        let stored = Stored::Plain(start..self.bytes.len());
        self.files.insert(path, stored);
    }

    /// A part's bytes; `None` when there is no such part.
    pub fn file(&self, path: &str) -> Option<Result<Vec<u8>, Failure>> {
        self.files.get(path).map(|stored| self.read(stored))
    }
}

impl Document for Archive {
    fn answer(&mut self, request: Request) -> Answer {
        match request {
            Request::Entry { path } => {
                let stored = self
                    .files
                    .get(&path)
                    .ok_or(Failure::ArchiveEntryUnavailable)?;
                Ok((Reply::Bytes, self.read(stored)?))
            }
            Request::Unlock { password } => {
                if !self.unlock(&password)? {
                    return Ok((Reply::Password { incorrect: true }, Vec::new()));
                }
                let entries = self.locked.take().ok_or(Failure::PreviewFailed)?;
                Ok((Reply::Archive { entries }, Vec::new()))
            }
            _ => Err(Failure::PreviewFailed),
        }
    }
}

fn expand_gzip(bytes: &[u8]) -> Result<Vec<u8>, Failure> {
    let size = bytes.len() as u64;
    let limit = MAX_BYTES.max(size).min(size * MAX_RATIO);
    let mut out = Vec::new();
    MultiGzDecoder::new(bytes)
        .take(limit + 1)
        .read_to_end(&mut out)
        .map_err(|_| Failure::PreviewFailed)?;
    if out.len() as u64 > limit {
        return Err(Failure::ArchiveExpandedTooLarge);
    }
    Ok(out)
}

/// The directory's place and number of entries, from the end of the file (`checkZipDirectory`).
fn zip_directory(bytes: &[u8], most: usize) -> Result<Range<usize>, Failure> {
    let unreadable = Failure::ZipUnreadable;
    let last = bytes.len().checked_sub(22).ok_or(unreadable.clone())?;
    let end = (last.saturating_sub(65_535)..=last)
        .rev()
        .find(|at| bytes[*at..].starts_with(b"PK\x05\x06"))
        .ok_or(unreadable.clone())?;
    let field = |at: usize| le16(bytes, end + at).unwrap_or(0);
    let wide = |at: usize| le32(bytes, end + at).unwrap_or(0);
    if end + 22 + usize::from(field(20)) != bytes.len() {
        return Err(unreadable);
    }
    let (mut count, mut size, mut start) = (
        u64::from(field(10)),
        u64::from(wide(12)),
        u64::from(wide(16)),
    );
    let mut stop = end as u64;
    if count == 0xffff || size == 0xffff_ffff || start == 0xffff_ffff {
        let locator = end.checked_sub(20).ok_or(Failure::Zip64Unsupported)?;
        let record = locator.checked_sub(56).ok_or(Failure::Zip64Unsupported)?;
        if !bytes[locator..].starts_with(b"PK\x06\x07")
            || !bytes[record..].starts_with(b"PK\x06\x06")
        {
            return Err(Failure::Zip64Unsupported);
        }
        let long = |at: usize| le64(bytes, record + at).unwrap_or(0);
        (count, size, start) = (long(32), long(40), long(48));
        stop = record as u64;
    }
    if count > most as u64 {
        return Err(Failure::ArchiveTooManyEntries);
    }
    // Something may stand in front of the archive, so the directory is found from its end.
    let from = stop.checked_sub(size).ok_or(Failure::ZipUnreadable)?;
    if start > from {
        return Err(Failure::ZipDirectoryDamaged);
    }
    Ok(from as usize..stop as usize)
}

impl Archive {
    fn read_zip(&mut self) -> Result<Vec<ArchiveEntry>, Failure> {
        let directory = zip_directory(&self.bytes, self.most)?;
        let damaged = || Failure::ZipDirectoryDamaged;
        // Offsets count from the archive's own start.
        let declared = zip_start(&self.bytes, &directory);
        let limit = (self.within)
            .max(self.bytes.len() as u64)
            .min(self.bytes.len() as u64 * MAX_RATIO);
        let mut entries: Vec<ArchiveEntry> = Vec::new();
        let mut total = 0_u64;
        let mut at = directory.start;
        while at < directory.end {
            let record = &self.bytes[at..directory.end];
            if !record.starts_with(b"PK\x01\x02") || record.len() < 46 {
                return Err(damaged());
            }
            if entries.len() == self.most {
                return Err(Failure::ArchiveTooManyEntries);
            }
            let short = |at: usize| le16(record, at).unwrap_or(0);
            let long = |at: usize| u64::from(le32(record, at).unwrap_or(0));
            let name_length = usize::from(short(28));
            let extra_length = usize::from(short(30));
            if name_length > MAX_NAME {
                return Err(Failure::ArchivePathTooLong);
            }
            let next = 46 + name_length + extra_length + usize::from(short(32));
            let name = record.get(46..46 + name_length).ok_or_else(damaged)?;
            let extra = record
                .get(46 + name_length..46 + name_length + extra_length)
                .ok_or_else(damaged)?;
            if next > record.len() {
                return Err(damaged());
            }
            let flags = short(8);
            let path = file_name(name);
            let (mut packed, mut size, mut offset) = (long(20), long(24), long(42));
            for (id, field) in extra_fields(extra) {
                if id == 1 {
                    let mut wide = field
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .map(|b| u64::from_le_bytes(*b));
                    for value in [&mut size, &mut packed, &mut offset] {
                        if *value == 0xffff_ffff {
                            *value = wide.next().ok_or_else(damaged)?;
                        }
                    }
                }
            }
            total = total.saturating_add(size);
            if total > limit {
                return Err(Failure::ArchiveExpandedTooLarge);
            }
            let local = usize::try_from(offset)
                .ok()
                .and_then(|offset| offset.checked_add(declared))
                .filter(|local| {
                    self.bytes
                        .get(*local..)
                        .is_some_and(|b| b.starts_with(b"PK\x03\x04"))
                })
                .ok_or_else(damaged)?;
            let skip = |at| usize::from(le16(&self.bytes, local + at).unwrap_or(0));
            let start = local + 30 + skip(26) + skip(28);
            let end = usize::try_from(packed)
                .ok()
                .and_then(|packed| start.checked_add(packed))
                .filter(|end| *end <= self.bytes.len())
                .ok_or_else(damaged)?;
            let mut method = short(10);
            let encryption = if flags & 1 == 0 {
                None
            } else if method == 99 {
                let (encryption, real) = extra_fields(extra)
                    .find(|(id, _)| *id == 0x9901)
                    .and_then(|(_, field)| Encryption::aes(field))
                    .ok_or(Failure::EncryptionUnsupported)?;
                method = real;
                Some(encryption)
            } else {
                // The check byte is the CRC's highest, or the time's when a descriptor follows.
                let check = if flags & 8 == 0 { short(18) } else { short(12) };
                Some(Encryption::Classic {
                    check: (check >> 8) as u8,
                })
            };
            let directory_entry = path.ends_with('/');
            entries.retain(|entry| entry.path != path);
            entries.push(ArchiveEntry {
                path: path.clone(),
                size: if directory_entry { 0 } else { size },
                modified: dos_time(short(14), short(12)),
                wall_clock: true,
                directory: directory_entry,
            });
            if !directory_entry {
                self.files.insert(
                    path,
                    Stored::Zip(ZipFile {
                        data: start..end,
                        size,
                        crc: long(16) as u32,
                        method,
                        encryption,
                    }),
                );
            }
            at += next;
        }
        Ok(entries)
    }

    fn read(&self, stored: &Stored) -> Result<Vec<u8>, Failure> {
        let size = match stored {
            Stored::Plain(range) => range.len() as u64,
            Stored::Zip(file) => file.size,
        };
        if size > MAX_ENTRY_BYTES {
            return Err(Failure::ArchiveEntryTooLarge);
        }
        match stored {
            Stored::Plain(range) => Ok(self.bytes[range.clone()].to_vec()),
            Stored::Zip(file) => self
                .read_zip_file(file)?
                .ok_or(Failure::ArchiveEntryDamaged),
        }
    }

    /// `None` when the password does not fit the entry.
    fn read_zip_file(&self, file: &ZipFile) -> Result<Option<Vec<u8>>, Failure> {
        let packed = &self.bytes[file.data.clone()];
        let decrypted;
        let packed = match &file.encryption {
            None => packed,
            Some(encryption) => match encryption.decrypt(packed, &self.password) {
                Some(bytes) => {
                    decrypted = bytes;
                    &decrypted
                }
                None => return Ok(None),
            },
        };
        let mut out = Vec::new();
        match file.method {
            0 => out.extend_from_slice(packed),
            8 => {
                let read = DeflateDecoder::new(packed)
                    .take(file.size + 1)
                    .read_to_end(&mut out);
                if read.is_err() {
                    return Ok(None);
                }
            }
            _ => return Err(Failure::ArchiveEntryUnavailable),
        }
        let unchecked = matches!(file.encryption, Some(Encryption::Aes { crc: false, .. }));
        let mut crc = flate2::Crc::new();
        crc.update(&out);
        if out.len() as u64 != file.size || (!unchecked && crc.sum() != file.crc) {
            return Ok(None);
        }
        Ok(Some(out))
    }

    fn password_opens(&self) -> Result<bool, Failure> {
        let smallest = self
            .files
            .values()
            .filter_map(|file| match file {
                Stored::Zip(file) if file.encryption.is_some() => Some(file),
                _ => None,
            })
            .min_by_key(|file| file.data.len());
        match smallest {
            Some(file) => Ok(self.read_zip_file(file)?.is_some()),
            None => Ok(true),
        }
    }

    fn read_tar(&mut self) -> Result<Vec<ArchiveEntry>, Failure> {
        let (entries, files) = tar(&self.bytes)?;
        self.files = files;
        Ok(entries)
    }
}

/// How far the archive starts into the file: something may stand in front of it.
fn zip_start(bytes: &[u8], directory: &Range<usize>) -> usize {
    let end = &bytes[directory.end..];
    let declared = if end.starts_with(b"PK\x06\x06") {
        le64(end, 48).and_then(|start| usize::try_from(start).ok())
    } else {
        le32(end, 16).map(|start| start as usize)
    };
    directory.start.saturating_sub(declared.unwrap_or(0))
}

fn extra_fields(mut extra: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let (id, length) = (le16(extra, 0)?, usize::from(le16(extra, 2)?));
        let field = extra.get(4..4 + length)?;
        extra = &extra[4 + length..];
        Some((id, field))
    })
}

/// `decodeFileName`: UTF-8, else the code page ZIP names were first written in.
fn file_name(bytes: &[u8]) -> String {
    const HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
    match std::str::from_utf8(bytes) {
        Ok(name) => name.to_owned(),
        Err(_) => bytes
            .iter()
            .filter_map(|byte| match byte.checked_sub(128) {
                None => Some(char::from(*byte)),
                Some(high) => HIGH.chars().nth(high.into()),
            })
            .collect(),
    }
}

/// Days from 1970-01-01 (Howard Hinnant's `days_from_civil`).
fn days(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year.rem_euclid(400);
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

fn dos_time(date: u16, time: u16) -> Option<i64> {
    let (date, time) = (i64::from(date), i64::from(time));
    let (month, day) = ((date >> 5) & 15, date & 31);
    (month > 0 && day > 0).then(|| {
        days(1980 + (date >> 9), month, day) * 86_400
            + (time >> 11) * 3600
            + ((time >> 5) & 63) * 60
            + (time & 31) * 2
    })
}

/// Old tar programs summed bytes as signed numbers, so either sum will do.
fn checksum_holds(header: &[u8], stored: u64) -> bool {
    let bytes = || {
        header.iter().enumerate().map(|(at, byte)| {
            if (148..156).contains(&at) {
                b' '
            } else {
                *byte
            }
        })
    };
    let sum: u64 = bytes().map(u64::from).sum();
    let signed: i64 = bytes().map(|byte| i64::from(byte.cast_signed())).sum();
    stored == sum || (stored != 0 && i64::try_from(stored) == Ok(signed))
}

fn starts_with_tar_header(bytes: &[u8]) -> bool {
    bytes.get(..512).is_some_and(|header| {
        let stored = field(&header[148..156]);
        let stored = stored.trim();
        !stored.is_empty()
            && u64::from_str_radix(stored, 8).is_ok_and(|stored| checksum_holds(header, stored))
    })
}

fn field(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn octal(bytes: &[u8]) -> Result<i64, Failure> {
    let text = field(bytes);
    let text = text.trim();
    if text.is_empty() {
        return Ok(0);
    }
    i64::from_str_radix(text, 8).map_err(|_| Failure::TarNumericFormat)
}

/// GNU tar writes numbers that do not fit as big-endian bytes.
fn number(bytes: &[u8]) -> Result<i64, Failure> {
    if bytes[0] & 0x80 == 0 {
        return octal(bytes);
    }
    let first = i128::from(bytes[0] & 0x7f) - i128::from(bytes[0] & 0x40) * 2;
    let value = bytes[1..]
        .iter()
        .fold(first, |value, byte| value << 8 | i128::from(*byte));
    i64::try_from(value).map_err(|_| Failure::ArchiveEntryDamaged)
}

/// The records of a pax header: `length key=value\n`.
fn pax(mut content: &[u8]) -> Result<Vec<(String, String)>, Failure> {
    let damaged = || Failure::TarMetadataDamaged;
    let mut records = Vec::new();
    while !content.is_empty() {
        let space = content
            .iter()
            .take(11)
            .position(|b| *b == b' ')
            .ok_or_else(damaged)?;
        let length: usize = std::str::from_utf8(&content[..space])
            .ok()
            .and_then(|length| length.parse().ok())
            .ok_or_else(damaged)?;
        let record = content
            .get(space + 1..length)
            .and_then(|record| record.strip_suffix(b"\n"))
            .ok_or_else(damaged)?;
        let record = String::from_utf8_lossy(record);
        let (key, value) = record.split_once('=').ok_or_else(damaged)?;
        records.push((key.to_owned(), value.to_owned()));
        content = &content[length..];
    }
    Ok(records)
}

type TarFiles = HashMap<String, Stored>;

fn tar(bytes: &[u8]) -> Result<(Vec<ArchiveEntry>, TarFiles), Failure> {
    let mut files: HashMap<String, Range<usize>> = HashMap::new();
    let mut entries: Vec<ArchiveEntry> = Vec::new();
    let (mut long_path, mut long_link) = (None, None);
    let (mut global, mut local) = (HashMap::new(), HashMap::new());
    let mut offset = 0;
    while let Some(header) = bytes.get(offset..offset + 512) {
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        if entries.len() >= MAX_ENTRIES {
            return Err(Failure::ArchiveTooManyEntries);
        }
        let stored = u64::try_from(octal(&header[148..156])?).unwrap_or(0);
        if !checksum_holds(header, stored) {
            return Err(Failure::TarHeaderDamaged);
        }
        let kind = header[156];
        let metadata = matches!(kind, b'L' | b'K' | b'x' | b'g');
        let attributes: HashMap<String, String> = if metadata {
            HashMap::new()
        } else {
            let mut all: HashMap<_, _> = global.clone();
            all.extend(local.drain());
            all
        };
        let size = match attributes.get("size") {
            Some(size) => size.parse().map_err(|_| Failure::ArchiveEntryDamaged)?,
            None => number(&header[124..136])?,
        };
        let content = usize::try_from(size)
            .ok()
            .and_then(|size| Some(offset + 512..(offset + 512).checked_add(size)?))
            .filter(|content| content.end <= bytes.len())
            .ok_or(Failure::ArchiveEntryDamaged)?;
        let after = content.end.next_multiple_of(512);
        match kind {
            b'L' => long_path = Some(field(&bytes[content])),
            b'K' => long_link = Some(field(&bytes[content])),
            b'x' | b'g' => {
                if content.len() > 65_536 {
                    return Err(Failure::ArchiveMetadataTooLarge);
                }
                let known = ["path", "linkpath", "size", "mtime"];
                for (key, value) in pax(&bytes[content])? {
                    if !known.contains(&key.as_str()) {
                        continue;
                    }
                    if kind == b'x' {
                        local.insert(key, value);
                    } else if value.is_empty() && key != "linkpath" {
                        global.remove(&key);
                    } else {
                        global.insert(key, value);
                    }
                }
            }
            _ => {
                let ustar = &header[257..265] == b"ustar\x0000";
                let prefix = if ustar {
                    field(&header[345..500])
                } else {
                    String::new()
                };
                let short = field(&header[..100]);
                let path = attributes
                    .get("path")
                    .filter(|path| !path.is_empty())
                    .cloned()
                    .or(long_path.take().filter(|path: &String| !path.is_empty()))
                    .unwrap_or_else(|| match (prefix.as_str(), short.as_str()) {
                        ("", _) => short,
                        (_, "") => prefix,
                        _ => format!("{prefix}/{short}"),
                    });
                let link = attributes
                    .get("linkpath")
                    .cloned()
                    .or(long_link.take())
                    .unwrap_or_else(|| field(&header[157..257]));
                long_path = None;
                if path.encode_utf16().count() > MAX_NAME {
                    return Err(Failure::ArchiveEntryDamaged);
                }
                let linked = files.get(&link).cloned();
                let file = matches!(kind, 0 | b'0' | b'7');
                if !(file || kind == b'5' || (kind == b'1' && linked.is_some())) {
                    files.remove(&path);
                    offset = after;
                    continue;
                }
                let modified = match attributes.get("mtime") {
                    Some(time) => time
                        .parse::<f64>()
                        .map_err(|_| Failure::TarMetadataDamaged)?
                        .floor() as i64,
                    None => number(&header[136..148])?,
                };
                let directory = kind == b'5' || (file && path.ends_with('/'));
                let content = linked.filter(|_| kind == b'1').unwrap_or(content);
                // A later member of the same name replaces the earlier one, as when extracted.
                entries.retain(|entry| entry.path != path);
                entries.push(ArchiveEntry {
                    path: path.clone(),
                    size: if directory { 0 } else { content.len() as u64 },
                    modified: Some(modified),
                    wall_clock: false,
                    directory,
                });
                if directory {
                    files.remove(&path);
                    files.remove(path.trim_end_matches('/'));
                } else {
                    files.insert(path, content);
                }
            }
        }
        offset = after;
    }
    entries.retain(|entry| entry.directory || files.contains_key(&entry.path));
    if entries.is_empty() {
        return Err(Failure::ArchiveEmpty);
    }
    let files = files
        .into_iter()
        .map(|(path, range)| (path, Stored::Plain(range)));
    Ok((entries, files.collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str, kind: u8, content: &[u8]) -> Vec<u8> {
        let mut header = vec![0_u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[124..135].copy_from_slice(format!("{:011o}", content.len()).as_bytes());
        header[136..147].copy_from_slice(b"14000000000");
        header[156] = kind;
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        header.extend(content);
        header.resize(header.len().next_multiple_of(512), 0);
        header
    }

    #[test]
    fn lists_the_last_of_each_name_in_a_tar() {
        let mut bytes = member("dir/", b'5', b"");
        bytes.extend(member("dir/a.txt", b'0', b"old"));
        bytes.extend(member("x", b'x', b"17 path=long.txt\n"));
        bytes.extend(member("short", b'0', b"pax"));
        bytes.extend(member("dir/a.txt", b'0', b"newer"));
        bytes.extend(member("pipe", b'6', b""));
        let (entries, files) = tar(&bytes).expect("a tar");
        let listed: Vec<_> = entries.iter().map(|e| (e.path.as_str(), e.size)).collect();
        assert_eq!(listed, [("dir/", 0), ("long.txt", 3), ("dir/a.txt", 5)]);
        assert_eq!(files.len(), 2);
        bytes[0] = b'X';
        assert_eq!(tar(&bytes).err(), Some(Failure::TarHeaderDamaged));
    }

    #[test]
    fn reads_dos_times_and_refuses_broken_directories() {
        // 2024-02-29 13:37:42
        assert_eq!(
            dos_time((44 << 9) | (2 << 5) | 29, (13 << 11) | (37 << 5) | 21),
            Some(1_709_213_862)
        );
        assert_eq!(dos_time(0, 0), None);
        assert!(zip_directory(b"PK", 2048).is_err());
        let mut end = b"PK\x05\x06".to_vec();
        end.resize(22, 0);
        assert_eq!(zip_directory(&end, 2048), Ok(0..0));
        end[10..12].copy_from_slice(&5000_u16.to_le_bytes());
        assert_eq!(
            zip_directory(&end, 2048),
            Err(Failure::ArchiveTooManyEntries)
        );
        end[10..12].copy_from_slice(&1_u16.to_le_bytes());
        end[12..16].copy_from_slice(&900_u32.to_le_bytes());
        assert_eq!(zip_directory(&end, 2048), Err(Failure::ZipUnreadable));
    }
}
