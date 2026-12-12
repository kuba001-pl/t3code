//! UTF-16 offsets. JS string lengths, text-delta `offset`s and schema `maxLength` checks all
//! count UTF-16 code units, not bytes or chars.

/// JS `string.length`.
pub fn len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Byte index of a UTF-16 offset, or `None` past the end or inside a surrogate pair.
pub fn byte_index(text: &str, offset: usize) -> Option<usize> {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        if units == offset {
            return Some(index);
        }
        units += ch.len_utf16();
        if units > offset {
            return None;
        }
    }
    (units == offset).then_some(text.len())
}

/// A text delta did not start where the held text ends.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("text delta at UTF-16 offset {offset}, but the held text is {held} units long")]
pub struct TextDeltaMismatch {
    pub offset: usize,
    pub held: usize,
}

/// Applies an append-only `text-delta` the way the TS client does: the delta must start exactly
/// at the end of the held text (`previousText.length === offset`).
pub fn apply_text_delta(
    text: &mut String,
    offset: usize,
    chunk: &str,
) -> Result<(), TextDeltaMismatch> {
    let held = len(text);
    if held != offset {
        return Err(TextDeltaMismatch { offset, held });
    }
    text.push_str(chunk);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_like_javascript() {
        assert_eq!(len("abc"), 3);
        assert_eq!(len("żółw"), 4);
        assert_eq!(len("🦀"), 2);
        assert_eq!(len("a🦀b"), 4);
    }

    #[test]
    fn maps_offsets_to_bytes() {
        let text = "a🦀ż";
        assert_eq!(byte_index(text, 0), Some(0));
        assert_eq!(byte_index(text, 1), Some(1));
        assert_eq!(byte_index(text, 2), None, "inside the surrogate pair");
        assert_eq!(byte_index(text, 3), Some(5));
        assert_eq!(byte_index(text, 4), Some(text.len()));
        assert_eq!(byte_index(text, 5), None);
    }

    #[test]
    fn applies_deltas_at_utf16_offsets() {
        let mut text = String::from("🦀 ok");
        apply_text_delta(&mut text, 5, ", done").unwrap();
        assert_eq!(text, "🦀 ok, done");
        assert_eq!(
            apply_text_delta(&mut text, 10, "x"),
            Err(TextDeltaMismatch {
                offset: 10,
                held: 11
            })
        );
    }
}
