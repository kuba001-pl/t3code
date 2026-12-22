//! `@pierre/highlights`, the lexers behind the web's code colours, as the C the mobile app builds
//! from their WebAssembly (`apps/mobile/modules/t3-highlights`).

use std::sync::{Mutex, PoisonError};

unsafe extern "C" {
    fn t3_highlights_tokenize(
        source: *const u8,
        length: usize,
        language: u8,
        records: *mut *const u32,
    ) -> i64;
}

/// Lexes `text` as `language` into `(end in UTF-16 units, token id)` pairs; the id `u32::MAX`
/// ends a line. Empty when the lexer cannot run.
pub fn tokenize(language: u8, text: &str) -> Vec<u32> {
    // The C module has one lexer instance.
    static LEXER: Mutex<()> = Mutex::new(());
    let _guard = LEXER.lock().unwrap_or_else(PoisonError::into_inner);
    let mut records = std::ptr::null();
    // SAFETY: `text` outlives the call and the lock serializes callers.
    let count =
        unsafe { t3_highlights_tokenize(text.as_ptr(), text.len(), language, &raw mut records) };
    match usize::try_from(count) {
        Ok(count) if !records.is_null() => {
            // SAFETY: `count` aligned values that stay valid until the next call, copied here.
            unsafe { std::slice::from_raw_parts(records, count) }.to_vec()
        }
        _ => Vec::new(),
    }
}
