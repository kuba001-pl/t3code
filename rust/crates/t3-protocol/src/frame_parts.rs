//! Large-frame splitting negotiated by `frameParts=1` (`packages/shared/src/socketFrameParts.ts`).
//!
//! Every part but the last starts with U+001E; the last has no prefix. No JSON message starts
//! with that character, so unprefixed frames are always whole.

/// Marks every part of a split frame except the last.
pub const PART_PREFIX: char = '\u{1e}';

/// Largest UTF-8 size of one part, prefix included.
pub const PART_BYTES: usize = 48 * 1024;

/// Client side: joins parts back into whole frames.
#[derive(Debug, Default)]
pub struct FramePartJoiner {
    pending: String,
}

impl FramePartJoiner {
    /// Returns the whole frame, or `None` while holding a prefixed part. A held part still
    /// counts as inbound traffic for liveness.
    pub fn push(&mut self, frame: &str) -> Option<String> {
        if let Some(part) = frame.strip_prefix(PART_PREFIX) {
            self.pending.push_str(part);
            return None;
        }
        if self.pending.is_empty() {
            return Some(frame.to_owned());
        }
        let mut whole = std::mem::take(&mut self.pending);
        whole.push_str(frame);
        Some(whole)
    }
}

/// Server side: splits on UTF-8 size, never inside a character. Frames whose UTF-16 length
/// times three fits in `part_bytes` stay whole, as in the TS server.
pub fn split_frame(frame: &str, part_bytes: usize) -> Vec<String> {
    if crate::utf16::len(frame) * 3 <= part_bytes {
        return vec![frame.to_owned()];
    }
    let prefix_len = PART_PREFIX.len_utf8();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut bytes = prefix_len;
    for (index, ch) in frame.char_indices() {
        if bytes + ch.len_utf8() > part_bytes {
            parts.push(format!("{PART_PREFIX}{}", &frame[start..index]));
            start = index;
            bytes = prefix_len;
        }
        bytes += ch.len_utf8();
    }
    parts.push(frame[start..].to_owned());
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_frames_pass_through() {
        assert_eq!(split_frame("{}", PART_BYTES), vec!["{}".to_owned()]);
        let mut joiner = FramePartJoiner::default();
        assert_eq!(joiner.push("{}").as_deref(), Some("{}"));
    }

    #[test]
    fn split_then_join_round_trips_multibyte_text() {
        let frame = format!("{{\"text\":\"{}\"}}", "zażółć 🦀 ".repeat(4000));
        let parts = split_frame(&frame, 1024);
        assert!(parts.len() > 10);
        for part in &parts[..parts.len() - 1] {
            assert!(part.starts_with(PART_PREFIX));
            assert!(part.len() <= 1024);
        }
        assert!(!parts.last().unwrap().starts_with(PART_PREFIX));
        let mut joiner = FramePartJoiner::default();
        let joined: Vec<String> = parts.iter().filter_map(|part| joiner.push(part)).collect();
        assert_eq!(joined, vec![frame]);
    }
}
