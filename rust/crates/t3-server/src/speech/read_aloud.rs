//! Text cut into pieces that a voice reads one after another (`packages/shared/src/readAloud.ts`).

use super::js;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    /// Where the piece starts in the text, in UTF-16 units.
    pub start: usize,
    pub text: String,
}

const CLOSERS: &str = "\"'”’）」』";

/// The end of the last sentence in `part`; `at_end` when nothing follows its last character.
fn last_sentence_end(part: &str, at_end: bool) -> Option<usize> {
    let mut end = None;
    let mut chars = part.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let after = at + c.len_utf8();
        let next = chars.peek().map(|(_, next)| *next);
        match c {
            '.' | '!' | '?' | '؟' | '۔' => match next {
                Some(space) if js::is_space(space) => end = Some(after + space.len_utf8()),
                None if at_end => end = Some(after),
                _ => {}
            },
            '。' | '！' | '？' => {
                let closer = next.filter(|next| CLOSERS.contains(*next));
                end = Some(after + closer.map_or(0, char::len_utf8));
            }
            _ => {}
        }
    }
    end
}

/// Splits at the ends of sentences into pieces of at most `limit` UTF-16 units.
pub(crate) fn split_spans(text: &str, limit: usize) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut rest = text.trim_start_matches(js::is_space);
    let mut start = js::length(&text[..text.len() - rest.len()]);
    rest = js::trim(rest);
    while js::length(rest) > limit {
        let mut units = 0;
        let cut = rest
            .char_indices()
            .find(|(_, c)| {
                units += c.len_utf16();
                units > limit
            })
            .map_or(rest.len(), |(at, _)| at);
        let part = &rest[..cut];
        let whole = js::length(part) == limit;
        let at = last_sentence_end(part, whole)
            .or_else(|| part.rfind(' ').filter(|at| *at > 0))
            .unwrap_or(cut);
        spans.push(Span {
            start,
            text: js::trim(&rest[..at]).to_owned(),
        });
        let next = js::trim(&rest[at..]);
        start += js::length(&rest[..rest.len() - next.len()]);
        rest = next;
    }
    if !rest.is_empty() {
        spans.push(Span {
            start,
            text: rest.to_owned(),
        });
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_end_with_sentences_and_know_their_place_in_the_text() {
        let text = "  One 😀 two. Three “four”?  Fünf sechs。』Seven";
        let spans = split_spans(text, 14);
        let units: Vec<u16> = text.encode_utf16().collect();
        for span in &spans {
            let part: Vec<u16> = span.text.encode_utf16().collect();
            assert!(part.len() <= 14);
            assert_eq!(units[span.start..span.start + part.len()], part);
        }
        let texts: Vec<_> = spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(
            texts,
            ["One 😀 two.", "Three “four”?", "Fünf sechs。』", "Seven"]
        );
    }
}
