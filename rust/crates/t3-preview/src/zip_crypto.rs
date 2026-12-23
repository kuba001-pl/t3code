//! The two ways ZIP entries are encrypted: PKWARE's old cipher and WinZip's AES.

use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use aes::{Aes128, Aes192, Aes256};
use hmac::{Hmac, Mac};
use sha1::Sha1;

pub enum Encryption {
    /// `check` is what the last byte of an entry's header decrypts to.
    Classic { check: u8 },
    Aes {
        key: usize,
        /// The entry's CRC is stored (AE-1); AE-2 leaves it out.
        crc: bool,
    },
}

impl Encryption {
    /// The extra field of an AES entry, and the compression under the encryption.
    pub fn aes(field: &[u8]) -> Option<(Self, u16)> {
        let &[version, 0, b'A', b'E', strength, low, high] = field else {
            return None;
        };
        let key = match strength {
            1 => 16,
            2 => 24,
            3 => 32,
            _ => return None,
        };
        let encryption = Self::Aes {
            key,
            crc: version == 1,
        };
        Some((encryption, u16::from_le_bytes([low, high])))
    }

    /// `None` when the password is wrong.
    pub fn decrypt(&self, bytes: &[u8], password: &[u8]) -> Option<Vec<u8>> {
        match self {
            Self::Classic { check } => classic(bytes, password, *check),
            Self::Aes { key, .. } => aes(bytes, password, *key),
        }
    }
}

fn classic(bytes: &[u8], password: &[u8], check: u8) -> Option<Vec<u8>> {
    let mut keys = Keys([0x1234_5678, 0x2345_6789, 0x3456_7890]);
    for byte in password {
        keys.update(*byte);
    }
    let plain: Vec<u8> = bytes.iter().map(|byte| keys.decrypt(*byte)).collect();
    (plain.get(11) == Some(&check)).then(|| plain[12..].to_vec())
}

struct Keys([u32; 3]);

impl Keys {
    fn update(&mut self, byte: u8) {
        let [a, b, c] = &mut self.0;
        *a = crc(*a, byte);
        *b = b
            .wrapping_add(*a & 0xff)
            .wrapping_mul(134_775_813)
            .wrapping_add(1);
        *c = crc(*c, (*b >> 24) as u8);
    }

    fn decrypt(&mut self, byte: u8) -> u8 {
        let mix = self.0[2] | 2;
        let plain = byte ^ (mix.wrapping_mul(mix ^ 1) >> 8) as u8;
        self.update(plain);
        plain
    }
}

fn crc(value: u32, byte: u8) -> u32 {
    let mut value = value ^ u32::from(byte);
    for _ in 0..8 {
        value = (value >> 1) ^ (0xedb8_8320 & (value & 1).wrapping_neg());
    }
    value
}

/// Salt, a two-byte password check, the data and a ten-byte seal.
fn aes(bytes: &[u8], password: &[u8], key: usize) -> Option<Vec<u8>> {
    let (salt, rest) = bytes.split_at_checked(key / 2)?;
    let (check, rest) = rest.split_at_checked(2)?;
    let (data, seal) = rest.split_at_checked(rest.len().checked_sub(10)?)?;
    let mut derived = vec![0; key * 2 + 2];
    pbkdf2::pbkdf2::<Hmac<Sha1>>(password, salt, 1000, &mut derived).ok()?;
    if derived[key * 2..] != *check {
        return None;
    }
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(&derived[key..key * 2]).ok()?;
    mac.update(data);
    mac.verify_truncated_left(seal).ok()?;
    let mut data = data.to_vec();
    match key {
        16 => count(&Aes128::new_from_slice(&derived[..key]).ok()?, &mut data),
        24 => count(&Aes192::new_from_slice(&derived[..key]).ok()?, &mut data),
        _ => count(&Aes256::new_from_slice(&derived[..key]).ok()?, &mut data),
    }
    Some(data)
}

/// Counter mode with WinZip's little-endian counter, which starts at one.
fn count(cipher: &impl BlockEncrypt<BlockSize = aes::cipher::consts::U16>, data: &mut [u8]) {
    for (index, block) in data.chunks_mut(16).enumerate() {
        let mut pad = GenericArray::from((index as u128 + 1).to_le_bytes());
        cipher.encrypt_block(&mut pad);
        for (byte, pad) in block.iter_mut().zip(pad) {
            *byte ^= pad;
        }
    }
}
