//! The archive reads the worker makes with yauzl (`validateEntrySizes`, `strictFileNames`):
//! central directory order, stored and deflated entries, names checked, sizes verified.

use std::io::Read;

use super::Stop;

pub struct Entry {
    pub name: String,
    flags: u16,
    method: u16,
    compressed_size: u64,
    pub uncompressed_size: u64,
    header_offset: u64,
    /// `externalFileAttributes`; the high half is the Unix mode.
    pub attributes: u32,
}

pub struct Archive {
    data: Vec<u8>,
    pub entries: Vec<Entry>,
}

fn fail(message: &str) -> Stop {
    Stop::Fail(message.to_owned())
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    data.get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    data.get(at..at + 8)
        .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";
const CP437_LOW: &str = "\u{0}☺☻♥♦♣♠•◘○◙♂♀♪♫☼►◄↕‼¶§▬↨↑↓→←∟↔▲▼";

fn cp437(bytes: &[u8]) -> String {
    let high: Vec<char> = CP437_HIGH.chars().collect();
    let low: Vec<char> = CP437_LOW.chars().collect();
    bytes
        .iter()
        .map(|b| match *b {
            0..=31 => low[*b as usize],
            127 => '⌂',
            128..=255 => high[*b as usize - 128],
            b => char::from(b),
        })
        .collect()
}

fn validate_name(name: &str) -> Result<(), Stop> {
    if name.contains('\\') {
        return Err(fail("invalid characters in fileName"));
    }
    let bytes = name.as_bytes();
    if name.starts_with('/')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
    {
        return Err(fail("absolute path"));
    }
    if name.split('/').any(|segment| segment == "..") {
        return Err(fail("invalid relative path"));
    }
    Ok(())
}

impl Archive {
    pub fn open(data: Vec<u8>) -> Result<Self, Stop> {
        let search_from = data.len().saturating_sub(22 + 0xffff);
        let eocd = (search_from..=data.len().saturating_sub(22))
            .rev()
            .find(|at| u32_at(&data, *at) == Some(0x0605_4b50))
            .ok_or_else(|| fail("end of central directory record signature not found"))?;
        let mut count = u64::from(u16_at(&data, eocd + 10).unwrap_or(0));
        let mut directory_offset = u64::from(u32_at(&data, eocd + 16).unwrap_or(0));
        if count == 0xffff || directory_offset == 0xffff_ffff {
            let locator = eocd
                .checked_sub(20)
                .filter(|at| u32_at(&data, *at) == Some(0x0706_4b50))
                .ok_or_else(|| fail("invalid zip64 end of central directory locator signature"))?;
            let record = u64_at(&data, locator + 8).unwrap_or(0) as usize;
            if u32_at(&data, record) != Some(0x0606_4b50) {
                return Err(fail(
                    "invalid zip64 end of central directory record signature",
                ));
            }
            count = u64_at(&data, record + 32).unwrap_or(0);
            directory_offset = u64_at(&data, record + 48).unwrap_or(0);
        }
        if count > 2048 {
            return Err(Stop::Truncation("Archive limit"));
        }
        let mut entries = Vec::new();
        let mut at = usize::try_from(directory_offset).map_err(|_| fail("bad offset"))?;
        for _ in 0..count {
            if u32_at(&data, at) != Some(0x0201_4b50) {
                return Err(fail("invalid central directory file header signature"));
            }
            let flags = u16_at(&data, at + 8).unwrap_or(0);
            let method = u16_at(&data, at + 10).unwrap_or(0);
            let mut compressed_size = u64::from(u32_at(&data, at + 20).unwrap_or(0));
            let mut uncompressed_size = u64::from(u32_at(&data, at + 24).unwrap_or(0));
            let name_length = usize::from(u16_at(&data, at + 28).unwrap_or(0));
            let extra_length = usize::from(u16_at(&data, at + 30).unwrap_or(0));
            let comment_length = usize::from(u16_at(&data, at + 32).unwrap_or(0));
            let mut header_offset = u64::from(u32_at(&data, at + 42).unwrap_or(0));
            let name_bytes = data
                .get(at + 46..at + 46 + name_length)
                .ok_or_else(|| fail("truncated central directory"))?;
            let extra = data
                .get(at + 46 + name_length..at + 46 + name_length + extra_length)
                .ok_or_else(|| fail("truncated central directory"))?;
            // Zip64 extended information replaces the saturated sizes, in order.
            let mut field = 0;
            while field + 4 <= extra.len() {
                let id = u16_at(extra, field).unwrap_or(0);
                let size = usize::from(u16_at(extra, field + 2).unwrap_or(0));
                if id == 0x0001 {
                    let mut cursor = field + 4;
                    if uncompressed_size == 0xffff_ffff {
                        uncompressed_size =
                            u64_at(extra, cursor).ok_or_else(|| fail("bad zip64 field"))?;
                        cursor += 8;
                    }
                    if compressed_size == 0xffff_ffff {
                        compressed_size =
                            u64_at(extra, cursor).ok_or_else(|| fail("bad zip64 field"))?;
                        cursor += 8;
                    }
                    if header_offset == 0xffff_ffff {
                        header_offset =
                            u64_at(extra, cursor).ok_or_else(|| fail("bad zip64 field"))?;
                    }
                }
                field += 4 + size;
            }
            let name = if flags & 0x800 != 0 {
                String::from_utf8_lossy(name_bytes).into_owned()
            } else {
                cp437(name_bytes)
            };
            validate_name(&name)?;
            entries.push(Entry {
                name,
                attributes: u32_at(&data, at + 38).unwrap_or(0),
                flags,
                method,
                compressed_size,
                uncompressed_size,
                header_offset,
            });
            at += 46 + name_length + extra_length + comment_length;
        }
        Ok(Self { data, entries })
    }

    pub fn encrypted(entry: &Entry) -> bool {
        entry.flags & 1 != 0
    }

    pub fn is_readable(entry: &Entry) -> bool {
        matches!(entry.method, 0 | 8)
    }

    pub fn compressed_size(entry: &Entry) -> u64 {
        entry.compressed_size
    }

    pub fn read(&self, entry: &Entry) -> Result<Vec<u8>, Stop> {
        let expected = usize::try_from(entry.uncompressed_size).map_err(|_| fail("bad size"))?;
        let mut bytes = Vec::with_capacity(expected.min(64 << 20));
        self.copy(entry, &mut bytes)?;
        Ok(bytes)
    }

    pub fn copy(&self, entry: &Entry, target: &mut impl std::io::Write) -> Result<(), Stop> {
        let at = usize::try_from(entry.header_offset).map_err(|_| fail("bad offset"))?;
        if u32_at(&self.data, at) != Some(0x0403_4b50) {
            return Err(fail("invalid local file header signature"));
        }
        let name_length = usize::from(u16_at(&self.data, at + 26).unwrap_or(0));
        let extra_length = usize::from(u16_at(&self.data, at + 28).unwrap_or(0));
        let start = at + 30 + name_length + extra_length;
        let size = usize::try_from(entry.compressed_size).map_err(|_| fail("bad size"))?;
        let raw = self
            .data
            .get(start..start.checked_add(size).ok_or_else(|| fail("bad size"))?)
            .ok_or_else(|| fail("file data overflows file bounds"))?;
        let mut contents: Box<dyn Read + '_> = match entry.method {
            0 => Box::new(raw),
            8 => Box::new(flate2::read::DeflateDecoder::new(raw)),
            _ => return Err(fail("unsupported compression method")),
        };
        let mut contents = contents
            .by_ref()
            .take(entry.uncompressed_size.saturating_add(1));
        let copied =
            std::io::copy(&mut contents, target).map_err(|_| fail("invalid deflate data"))?;
        if copied != entry.uncompressed_size {
            return Err(fail("uncompressed size mismatch"));
        }
        Ok(())
    }
}
