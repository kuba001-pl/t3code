//! Case-folded matching (`packages/shared/src/threadSearch.ts`). Offsets count UTF-16 units of the
//! text searched, as clients highlight by them.

/// A typed straight quote finds a curly one.
fn fold_char(character: char) -> char {
    match character {
        'ς' => 'σ',
        '‘' | '’' => '\'',
        '“' | '”' => '"',
        other => other,
    }
}

/// Lowercased text whose units line up with the original's.
fn fold(text: &str) -> Vec<char> {
    let mut folded = Vec::with_capacity(text.len());
    for character in text.chars() {
        let mut lowered = character.to_lowercase();
        let (first, more) = (lowered.next(), lowered.next());
        folded.push(match first {
            // İ lowers to an i and a combining dot, which is left out.
            Some(first) if more.is_none() || character == 'İ' => {
                if first.len_utf16() == character.len_utf16() {
                    fold_char(first)
                } else {
                    character
                }
            }
            _ => character,
        });
    }
    folded
}

/// JavaScript's `\s`.
pub fn is_space(character: char) -> bool {
    character == '\u{feff}' || (character.is_whitespace() && character != '\u{85}')
}

/// A query, folded once for every text it is looked for in.
pub struct Query {
    /// The characters between runs of whitespace. A blank end part means the query starts or ends
    /// with whitespace.
    words: Vec<Vec<char>>,
}

/// Where a hit starts and how long it is, in characters.
struct Hit {
    start: usize,
    length: usize,
}

impl Query {
    pub fn new(query: &str) -> Self {
        let mut words = vec![Vec::new()];
        let mut in_space = false;
        for character in fold(query) {
            if is_space(character) {
                if !in_space {
                    words.push(Vec::new());
                }
                in_space = true;
            } else {
                in_space = false;
                words.last_mut().expect("a first word").push(character);
            }
        }
        Self { words }
    }

    /// The end of a hit starting at `start`. Whitespace in the query stands for any run of it.
    fn hit_end(&self, text: &[char], start: usize) -> Option<usize> {
        // A leading run starts only where whitespace starts.
        if self.words[0].is_empty()
            && self.words.len() > 1
            && start > 0
            && is_space(text[start - 1])
        {
            return None;
        }
        let mut at = start;
        for (index, word) in self.words.iter().enumerate() {
            if index > 0 {
                let run = text[at..].iter().take_while(|c| is_space(**c)).count();
                if run == 0 {
                    return None;
                }
                at += run;
            }
            if !text[at..].starts_with(word) {
                return None;
            }
            at += word.len();
        }
        (at > start).then_some(at)
    }

    fn hits(&self, text: &str, mut found: impl FnMut(Hit)) {
        let folded = fold(text);
        let mut at = 0;
        while at < folded.len() {
            match self.hit_end(&folded, at) {
                Some(end) => {
                    found(Hit {
                        start: at,
                        length: end - at,
                    });
                    at = end;
                }
                None => at += 1,
            }
        }
    }

    pub fn count(&self, segments: &[String]) -> usize {
        let mut count = 0;
        for text in segments {
            self.hits(text, |_| count += 1);
        }
        count
    }

    /// `startOccurrence`: a search snippet is cut from the message's source, which the rendered
    /// text differs from, so its hit is the one sharing the most letters and digits on both sides.
    pub fn nearest(&self, segments: &[String], before: &str, after: &str) -> usize {
        // Hits are numbered per segment, but a snippet reads on past a paragraph or heading.
        let whole = letters(&segments.join("\n"));
        let before: Vec<char> = letters(before).into_iter().map(|(_, c)| c).rev().collect();
        let after: Vec<char> = letters(after).into_iter().map(|(_, c)| c).collect();
        let shared = |snippet: &[char], text: &mut dyn Iterator<Item = char>| {
            snippet
                .iter()
                .zip(text)
                .take_while(|(left, right)| **left == *right)
                .count()
        };
        let (mut best, mut best_shared) = (0, 0);
        let (mut occurrence, mut base) = (0, 0);
        for text in segments {
            self.hits(text, |hit| {
                let start = base + hit.start;
                let end = start + hit.length;
                let left = whole.partition_point(|(at, _)| *at < start);
                let right = whole.partition_point(|(at, _)| *at < end);
                let common = shared(&before, &mut whole[..left].iter().rev().map(|(_, c)| *c))
                    + shared(&after, &mut whole[right..].iter().map(|(_, c)| *c));
                if common > best_shared {
                    (best, best_shared) = (occurrence, common);
                }
                occurrence += 1;
            });
            base += text.chars().count() + 1;
        }
        best
    }
}

/// The letters and digits of `text`, with their character positions.
fn letters(text: &str) -> Vec<(usize, char)> {
    text.chars()
        .enumerate()
        .filter(|(_, character)| character.is_alphanumeric())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::Query;

    #[test]
    fn hits_follow_what_a_reader_sees() {
        let count = |query: &str, text: &str| Query::new(query).count(&[text.to_owned()]);
        assert_eq!(count("don't", "Don’t, DON'T"), 2);
        assert_eq!(count("a  b", "a b a\n b ab"), 2);
        assert_eq!(count(" b", "a  b"), 1);
        assert_eq!(count("aa", "aaaa"), 2);
        assert_eq!(count("i", "İi"), 2);
        let segments = ["the port one".to_owned(), "that port two".to_owned()];
        assert_eq!(
            Query::new("port").nearest(&segments, "**that** ", " `two`"),
            1
        );
    }
}
