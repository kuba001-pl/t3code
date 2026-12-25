//! What JavaScript means by white space, lengths and rounding.

/// `\s`, for the inside of a character class.
pub(crate) const SPACE: &str = r"\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";

pub(crate) fn is_space(c: char) -> bool {
    c == '\u{FEFF}' || (c.is_whitespace() && c != '\u{85}')
}

pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `String.prototype.length`.
pub(crate) fn length(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// `Math.round`.
pub(crate) fn round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// `text.split(/\s+/)` of a trimmed text.
pub(crate) fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(is_space).filter(|word| !word.is_empty())
}

/// `text.replace(/\s+/g, " ").trim()`.
pub(crate) fn single_spaced(text: &str) -> String {
    words(text).collect::<Vec<_>>().join(" ")
}

/// A number as JSON has it from JavaScript: without a fraction when it has none.
pub(crate) fn number(value: f64) -> serde_json::Value {
    if value.fract() == 0.0 && value.abs() < 9e15 {
        serde_json::json!(value as i64)
    } else {
        serde_json::json!(value)
    }
}
