//! Character sets and slices the clean-up rules share.

pub(crate) fn is_word(word: &str, set: &[&str]) -> bool {
    set.contains(&word)
}

pub(crate) fn trim_start<'a>(text: &'a str, set: &str) -> &'a str {
    text.trim_start_matches(|c| set.contains(c))
}

pub(crate) fn trim_end<'a>(text: &'a str, set: &str) -> &'a str {
    text.trim_end_matches(|c| set.contains(c))
}

pub(crate) fn trim<'a>(text: &'a str, set: &str) -> &'a str {
    trim_end(trim_start(text, set), set)
}

pub(crate) fn ends_with_any(text: &str, set: &str) -> bool {
    text.chars().next_back().is_some_and(|c| set.contains(c))
}

pub(crate) fn starts_with_any(text: &str, set: &str) -> bool {
    text.chars().next().is_some_and(|c| set.contains(c))
}

pub(crate) fn contains_any(text: &str, set: &str) -> bool {
    text.chars().any(|c| set.contains(c))
}

/// Words with the byte offset of each.
pub(crate) fn whitespace_words(text: &str) -> Vec<(&str, usize)> {
    text.split_whitespace()
        .map(|word| (word, word.as_ptr() as usize - text.as_ptr() as usize))
        .collect()
}

/// A lower-case letter directly before an upper-case one.
pub(crate) fn has_inner_capital(text: &str) -> bool {
    text.chars()
        .zip(text.chars().skip(1))
        .any(|(a, b)| a.is_lowercase() && b.is_uppercase())
}
