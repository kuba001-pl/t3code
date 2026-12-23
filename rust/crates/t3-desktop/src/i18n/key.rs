// Shared by the build script, which stores every message under this number, and the app, which
// looks a message up by its English text.

/// FNV-1a.
pub const fn key(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut at = 0;
    while at < bytes.len() {
        hash = (hash ^ bytes[at] as u64).wrapping_mul(0x0100_0000_01b3);
        at += 1;
    }
    hash
}

/// The languages besides English, in the order of the catalogs (`gt.config.json`).
pub const LANGUAGES: [&str; 10] = [
    "de", "es", "fr", "ja", "ko", "pl", "pt-BR", "ru", "sv", "zh",
];

// Marks of a message with values (see `i18n.rs`).
pub const VALUE: char = '\u{1}';
pub const NAME_END: char = '\u{2}';
pub const ELEMENT: char = '\u{3}';
pub const ELEMENT_END: char = '\u{4}';
pub const CHOICE: char = '\u{5}';
pub const BRANCH_END: char = '\u{6}';
pub const CHOICE_END: char = '\u{7}';
pub const RECORD: char = '\u{1e}';
pub const FIELD: char = '\u{1f}';
