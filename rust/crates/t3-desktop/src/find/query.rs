//! Case-folded matching (`packages/shared/src/threadSearch.ts`), over text as it is drawn.

use std::ops::Range;

/// A typed straight quote finds a curly one.
fn fold_char(character: char) -> char {
    match character {
        'ς' => 'σ',
        '‘' | '’' => '\'',
        '“' | '”' => '"',
        other => other,
    }
}

/// One folded character for each of the text's own.
fn fold(character: char) -> char {
    let mut lowered = character.to_lowercase();
    match (lowered.next(), lowered.next()) {
        // İ lowers to an i and a combining dot, which is left out.
        (Some(first), more) if more.is_none() || character == 'İ' => {
            if first.len_utf16() == character.len_utf16() {
                fold_char(first)
            } else {
                character
            }
        }
        _ => character,
    }
}

/// JavaScript's `\s`.
fn is_space(character: char) -> bool {
    character == '\u{feff}' || (character.is_whitespace() && character != '\u{85}')
}

/// A query, folded once for every text it is looked for in.
#[derive(Clone, PartialEq)]
pub struct Query {
    /// The characters between runs of whitespace, which stand for any run of it.
    words: Vec<Vec<char>>,
}

impl Query {
    pub fn new(query: &str) -> Self {
        Self {
            words: query
                .split(is_space)
                .filter(|word| !word.is_empty())
                .map(|word| word.chars().map(fold).collect())
                .collect(),
        }
    }

    fn hit_end(&self, text: &[(usize, char)], start: usize) -> Option<usize> {
        let mut at = start;
        for (index, word) in self.words.iter().enumerate() {
            if index > 0 {
                let run = text[at..].iter().take_while(|(_, c)| is_space(*c)).count();
                if run == 0 {
                    return None;
                }
                at += run;
            }
            let rest = &text[at..];
            if rest.len() < word.len() || !rest.iter().zip(word).all(|((_, a), b)| a == b) {
                return None;
            }
            at += word.len();
        }
        (at > start).then_some(at)
    }

    /// The byte ranges of the hits in `text`.
    pub fn hits(&self, text: &str) -> Vec<Range<usize>> {
        let folded: Vec<(usize, char)> = text
            .char_indices()
            .map(|(at, character)| (at, fold(character)))
            .collect();
        let byte = |at: usize| folded.get(at).map_or(text.len(), |(byte, _)| *byte);
        let mut hits = Vec::new();
        let mut at = 0;
        while at < folded.len() {
            match self.hit_end(&folded, at) {
                Some(end) => {
                    hits.push(byte(at)..byte(end));
                    at = end;
                }
                None => at += 1,
            }
        }
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::Query;

    #[test]
    fn hits_are_the_ranges_drawn() {
        let hits = |query: &str, text: &'static str| -> Vec<&'static str> {
            Query::new(query)
                .hits(text)
                .into_iter()
                .map(|range| &text[range])
                .collect()
        };
        assert_eq!(hits("don't", "Don’t, żDON'T"), ["Don’t", "DON'T"]);
        assert_eq!(hits("a  b", "a b a\n b ab"), ["a b", "a\n b"]);
        assert_eq!(hits("aa", "aaaaa"), ["aa", "aa"]);
        assert_eq!(hits("ΣΑΣ", "σας"), ["σας"]);
        assert!(hits("", "text").is_empty());
    }
}
