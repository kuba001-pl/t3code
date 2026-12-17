//! JavaScript string semantics thread search relies on: UTF-16 offsets, the regex character
//! classes `paletteSearch.ts` tests single units with, and a small backtracking matcher for the
//! phrase and accent patterns it builds (`wordsTogether`, `accentedWordPattern`).

use icu_normalizer::{ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed};
use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory;

pub type U16 = Vec<u16>;

pub fn u16s(text: &str) -> U16 {
    text.encode_utf16().collect()
}

pub fn string(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// `text[index]` as a code unit; `None` out of range (JS `undefined`, read as `""`).
pub fn at(text: &[u16], index: isize) -> Option<u32> {
    usize::try_from(index)
        .ok()
        .and_then(|index| text.get(index))
        .map(|unit| u32::from(*unit))
}

/// `codePointAt(index)`.
pub fn code_point_at(text: &[u16], index: usize) -> Option<u32> {
    let first = u32::from(*text.get(index)?);
    if (0xd800..=0xdbff).contains(&first)
        && let Some(&second) = text.get(index + 1)
        && (0xdc00..=0xdfff).contains(&second)
    {
        return Some(0x10000 + ((first - 0xd800) << 10) + (u32::from(second) - 0xdc00));
    }
    Some(first)
}

/// The code point ending right before `index`, as a `u`-mode lookbehind reads it.
pub fn code_point_before(text: &[u16], index: usize) -> Option<u32> {
    if index == 0 {
        return None;
    }
    let last = u32::from(text[index - 1]);
    if (0xdc00..=0xdfff).contains(&last) && index >= 2 {
        let first = u32::from(text[index - 2]);
        if (0xd800..=0xdbff).contains(&first) {
            return Some(0x10000 + ((first - 0xd800) << 10) + (last - 0xdc00));
        }
    }
    Some(last)
}

pub fn cp_len(cp: u32) -> usize {
    if cp > 0xffff { 2 } else { 1 }
}

/// `Array.from(text)`: code points with their unit lengths (lone surrogates stay single).
pub fn code_points(text: &[u16]) -> Vec<(u32, usize)> {
    let mut out = Vec::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let cp = code_point_at(text, index).unwrap_or_default();
        let len = cp_len(cp);
        out.push((cp, len));
        index += len;
    }
    out
}

fn category(cp: u32) -> GeneralCategory {
    CodePointMapData::<GeneralCategory>::new().get32(cp)
}

/// `[\p{L}\p{N}]`.
pub fn is_alnum(cp: Option<u32>) -> bool {
    cp.is_some_and(|cp| {
        matches!(
            category(cp),
            GeneralCategory::UppercaseLetter
                | GeneralCategory::LowercaseLetter
                | GeneralCategory::TitlecaseLetter
                | GeneralCategory::ModifierLetter
                | GeneralCategory::OtherLetter
                | GeneralCategory::DecimalNumber
                | GeneralCategory::LetterNumber
                | GeneralCategory::OtherNumber
        )
    })
}

pub fn is_letter(cp: Option<u32>) -> bool {
    cp.is_some_and(|cp| {
        matches!(
            category(cp),
            GeneralCategory::UppercaseLetter
                | GeneralCategory::LowercaseLetter
                | GeneralCategory::TitlecaseLetter
                | GeneralCategory::ModifierLetter
                | GeneralCategory::OtherLetter
        )
    })
}

pub fn is_digit(cp: Option<u32>) -> bool {
    cp.is_some_and(|cp| {
        matches!(
            category(cp),
            GeneralCategory::DecimalNumber
                | GeneralCategory::LetterNumber
                | GeneralCategory::OtherNumber
        )
    })
}

pub fn is_lower(cp: Option<u32>) -> bool {
    cp.is_some_and(|cp| category(cp) == GeneralCategory::LowercaseLetter)
}

pub fn is_upper(cp: Option<u32>) -> bool {
    cp.is_some_and(|cp| category(cp) == GeneralCategory::UppercaseLetter)
}

/// `\p{So}`.
pub fn is_symbol(cp: Option<u32>) -> bool {
    cp.is_some_and(|cp| category(cp) == GeneralCategory::OtherSymbol)
}

/// `\p{M}`.
pub fn is_mark(cp: u32) -> bool {
    matches!(
        category(cp),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

/// `LETTER_MARK`: a vowel sign or accent, not a variation selector.
pub fn is_letter_mark(cp: Option<u32>) -> bool {
    cp.is_some_and(|cp| {
        !(0xfe00..=0xfe0f).contains(&cp)
            && !(0xe0100..=0xe01ef).contains(&cp)
            && matches!(
                category(cp),
                GeneralCategory::NonspacingMark | GeneralCategory::SpacingMark
            )
    })
}

/// `COMBINING_ACCENT`.
pub fn is_combining_accent(cp: Option<u32>) -> bool {
    cp.is_some_and(
        |cp| matches!(cp, 0x300..=0x36f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0xfe20..=0xfe2f),
    )
}

/// `INDEX_DROPPED_ACCENTS`, the separate accents SQLite's `remove_diacritics 1` drops.
pub const INDEX_DROPPED_ACCENTS: &str = "\u{0300}\u{0301}\u{0302}\u{0303}\u{0304}\u{0306}\u{0307}\u{0308}\u{0309}\u{030a}\u{030b}\u{030c}\u{030f}\u{0311}\u{031b}\u{0323}\u{0324}\u{0325}\u{0326}\u{0327}\u{0328}\u{032d}\u{032e}\u{0330}\u{0331}";

pub fn is_dropped_accent(cp: Option<u32>) -> bool {
    cp.and_then(char::from_u32)
        .is_some_and(|c| INDEX_DROPPED_ACCENTS.contains(c))
}

/// JS `\s`.
pub fn is_space(cp: Option<u32>) -> bool {
    cp.is_some_and(|cp| {
        matches!(
            cp,
            0x09..=0x0d
                | 0x20
                | 0xa0
                | 0x1680
                | 0x2000..=0x200a
                | 0x2028
                | 0x2029
                | 0x202f
                | 0x205f
                | 0x3000
                | 0xfeff
        )
    })
}

pub fn is_space_char(c: char) -> bool {
    is_space(Some(c as u32))
}

/// `/[\u0080-￿]/.test(text)`.
pub fn non_ascii(text: &[u16]) -> bool {
    text.iter().any(|unit| *unit >= 0x80)
}

pub fn nfc(text: &str) -> String {
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .into_owned()
}

pub fn nfd(text: &str) -> String {
    DecomposingNormalizerBorrowed::new_nfd()
        .normalize(text)
        .into_owned()
}

/// `String.prototype.toLowerCase` (full mappings, final sigma).
pub fn to_lower(text: &str) -> String {
    text.to_lowercase()
}

/// `indexOf(needle, from)` over code units.
pub fn index_of(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= haystack.len()).then_some(from);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    (from..=haystack.len() - needle.len()).find(|&index| haystack[index..].starts_with(needle))
}

/// `lastIndexOf(needle, from)`: the last match starting at or before `from`.
pub fn last_index_of(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    let last = from.min(haystack.len() - needle.len());
    (0..=last)
        .rev()
        .find(|&index| haystack[index..].starts_with(needle))
}

pub fn slice(text: &[u16], from: usize) -> &[u16] {
    &text[from.min(text.len())..]
}

/// JS `trim()`.
pub fn trim(text: &[u16]) -> &[u16] {
    let mut start = 0;
    let mut end = text.len();
    while start < end && is_space(Some(u32::from(text[start]))) {
        start += 1;
    }
    while end > start && is_space(Some(u32::from(text[end - 1]))) {
        end -= 1;
    }
    &text[start..end]
}

/// `text.split(/\s+/).filter(nonEmpty)`.
pub fn split_spaces(text: &[u16]) -> Vec<U16> {
    text.split(|unit| is_space(Some(u32::from(*unit))))
        .filter(|part| !part.is_empty())
        .map(<[u16]>::to_vec)
        .collect()
}

/// `text.replace(/\s+/g, " ")`.
pub fn collapse_spaces(text: &[u16]) -> U16 {
    let mut out = Vec::with_capacity(text.len());
    let mut in_space = false;
    for unit in text {
        if is_space(Some(u32::from(*unit))) {
            if !in_space {
                out.push(u16::from(b' '));
            }
            in_space = true;
        } else {
            out.push(*unit);
            in_space = false;
        }
    }
    out
}

/// The single-character simple lowercase, standing in for the `i` flag's case folding.
fn fold_case(cp: u32) -> u32 {
    let Some(c) = char::from_u32(cp) else {
        return cp;
    };
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(single), None) => single as u32,
        _ => cp,
    }
}

/// One element of a compiled phrase pattern.
#[derive(Clone, Debug)]
pub enum Element {
    Literal(u32),
    /// `(?:(?<=[\p{L}\p{N}])[DROPPED]+)?` between a word's letters.
    Inside,
    /// `(?:(?<=[\p{L}\p{N}])[ACCENT]{1,max})?`; `None` is unbounded.
    Accents(Option<usize>),
    /// `(?![^\S\n]*\n[^\S\n]*\n)`.
    NoBlankLine,
    /// `\s{1,max}`.
    Spaces(usize),
    /// `(?=\s)[^\S\n]*(?:\n[^\S\n]*)?`.
    ParagraphGap,
    /// `(?<![\p{L}\p{N}])`.
    NotAfterAlnum,
    /// `(?!ACCENT*[\p{L}\p{N}])`.
    NotBeforeWord,
}

#[derive(Clone, Debug)]
pub struct Pattern {
    pub elements: Vec<Element>,
    pub ignore_case: bool,
}

type CodePointTest = fn(Option<u32>) -> bool;

impl Pattern {
    /// `exec` from `from`: the leftmost match, its first successful path in backtracking order.
    pub fn exec(&self, text: &[u16], from: usize) -> Option<(usize, usize)> {
        let mut start = from;
        while start <= text.len() {
            if let Some(end) = self.match_at(text, 0, start) {
                return Some((start, end));
            }
            if start == text.len() {
                break;
            }
            start += code_point_at(text, start).map_or(1, cp_len);
        }
        None
    }

    fn match_at(&self, text: &[u16], element: usize, pos: usize) -> Option<usize> {
        let Some(current) = self.elements.get(element) else {
            return Some(pos);
        };
        let next = element + 1;
        let cp = |index: usize| code_point_at(text, index);
        match current {
            Element::Literal(expected) => {
                let found = cp(pos)?;
                let equal = found == *expected
                    || (self.ignore_case && fold_case(found) == fold_case(*expected));
                if !equal {
                    return None;
                }
                self.match_at(text, next, pos + cp_len(found))
            }
            Element::Inside | Element::Accents(_) => {
                let (test, max): (CodePointTest, Option<usize>) = match current {
                    Element::Inside => (is_dropped_accent, None),
                    Element::Accents(max) => (is_combining_accent, *max),
                    _ => unreachable!(),
                };
                let mut ends = Vec::new();
                if is_alnum(code_point_before(text, pos)) {
                    let mut at = pos;
                    while max.is_none_or(|max| ends.len() < max) {
                        match cp(at) {
                            Some(found) if test(Some(found)) => {
                                at += cp_len(found);
                                ends.push(at);
                            }
                            _ => break,
                        }
                    }
                }
                ends.iter()
                    .rev()
                    .find_map(|end| self.match_at(text, next, *end))
                    .or_else(|| self.match_at(text, next, pos))
            }
            Element::NoBlankLine => {
                let skip = |mut at: usize| {
                    while let Some(found) = cp(at) {
                        if found == 0x0a || !is_space(Some(found)) {
                            break;
                        }
                        at += cp_len(found);
                    }
                    at
                };
                let first = skip(pos);
                let blank = cp(first) == Some(0x0a) && cp(skip(first + 1)) == Some(0x0a);
                if blank {
                    return None;
                }
                self.match_at(text, next, pos)
            }
            Element::Spaces(max) => {
                let mut ends = Vec::new();
                let mut at = pos;
                while ends.len() < *max {
                    match cp(at) {
                        Some(found) if is_space(Some(found)) => {
                            at += cp_len(found);
                            ends.push(at);
                        }
                        _ => break,
                    }
                }
                ends.iter()
                    .rev()
                    .find_map(|end| self.match_at(text, next, *end))
            }
            Element::ParagraphGap => {
                if !is_space(cp(pos)) {
                    return None;
                }
                let run = |from: usize| {
                    let mut ends = vec![from];
                    let mut at = from;
                    while let Some(found) = cp(at) {
                        if found == 0x0a || !is_space(Some(found)) {
                            break;
                        }
                        at += cp_len(found);
                        ends.push(at);
                    }
                    ends
                };
                for end in run(pos).into_iter().rev() {
                    if cp(end) == Some(0x0a) {
                        for after in run(end + 1).into_iter().rev() {
                            if let Some(found) = self.match_at(text, next, after) {
                                return Some(found);
                            }
                        }
                    }
                    if let Some(found) = self.match_at(text, next, end) {
                        return Some(found);
                    }
                }
                None
            }
            Element::NotAfterAlnum => {
                if is_alnum(code_point_before(text, pos)) {
                    return None;
                }
                self.match_at(text, next, pos)
            }
            Element::NotBeforeWord => {
                let mut at = pos;
                while let Some(found) = cp(at) {
                    if !is_combining_accent(Some(found)) {
                        break;
                    }
                    at += cp_len(found);
                }
                if is_alnum(cp(at)) {
                    return None;
                }
                self.match_at(text, next, pos)
            }
        }
    }
}

/// Milliseconds since the epoch for an ISO date (`Date.parse`), NaN when it does not parse.
pub fn date_parse(text: &str) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    text.parse::<jiff::Timestamp>()
        .map_or(f64::NAN, |at| at.as_millisecond() as f64)
}

/// JS `Math.max` of two numbers (NaN wins).
pub fn js_max(left: f64, right: f64) -> f64 {
    if left.is_nan() || right.is_nan() {
        f64::NAN
    } else {
        left.max(right)
    }
}

/// JS `Math.min` of two numbers (NaN wins).
pub fn js_min(left: f64, right: f64) -> f64 {
    if left.is_nan() || right.is_nan() {
        f64::NAN
    } else {
        left.min(right)
    }
}

/// A comparator chain of `a - b || c - d || …`: the first difference that is neither zero nor
/// NaN decides, as a JS sort comparator reads it.
pub fn chain(differences: impl IntoIterator<Item = f64>) -> std::cmp::Ordering {
    for difference in differences {
        if difference != 0.0 && !difference.is_nan() {
            return if difference < 0.0 {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
    }
    std::cmp::Ordering::Equal
}

/// `left.localeCompare(right)` for the ISO timestamps thread search compares.
pub fn locale_compare(left: &str, right: &str) -> f64 {
    match left.cmp(right) {
        std::cmp::Ordering::Less => -1.0,
        std::cmp::Ordering::Equal => 0.0,
        std::cmp::Ordering::Greater => 1.0,
    }
}
