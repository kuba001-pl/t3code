//! The palette's ranking (`packages/shared/src/paletteSearch.ts`), the part thread search uses:
//! title, branch, pull request and project matching, message grading, and the rank order. Offsets
//! are UTF-16 units and every character test reads one unit, as the TS does.

use std::sync::LazyLock;

use fancy_regex::Regex;

use super::js::{
    self, Element, Pattern, U16, at, chain, code_point_at, code_points, is_alnum,
    is_combining_accent, is_digit, is_dropped_accent, is_letter, is_letter_mark, is_lower,
    is_space, is_symbol, is_upper, u16s,
};
use crate::orchestration::opens::{fold_character, picked_query};

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const HALF_LIFE_MS: f64 = 14.0 * DAY_MS;
const PICK_WINDOW_MS: f64 = 21.0 * DAY_MS;
const PICK_PREFIX_MIN_LENGTH: usize = 3;

const WHOLE_WORD: f64 = 1.0;
const WHOLE_NAME: f64 = 1.5;
const MID_WORD: f64 = 0.3;
const TYPO: f64 = 0.45;
const JOINED_WORDS: f64 = 0.6;

const FILLER_WORDS: &[&str] = &[
    "a", "an", "and", "for", "in", "of", "on", "the", "to", "with",
];

/// JS `\s` and `\S` as regex classes.
const WS: &str = r"[\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";
const NOT_WS: &str = r"[^\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("palette search pattern")
}

fn is_apostrophe(cp: Option<u32>) -> bool {
    matches!(cp, Some(0x27 | 0x2019))
}

fn is_join_control(cp: Option<u32>) -> bool {
    matches!(cp, Some(0x200c | 0x200d))
}

fn is_spaceless(cp: Option<u32>) -> bool {
    cp.is_some_and(|cp| matches!(cp, 0xe00..=0xeff | 0x1000..=0x109f | 0x1780..=0x17ff))
}

fn is_cjk(cp: u32) -> bool {
    matches!(cp, 0x3040..=0x30ff | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff)
}

fn has_cjk_word(token: &[u16]) -> bool {
    code_points(token)
        .iter()
        .any(|(cp, _)| is_cjk(*cp) || (0xac00..=0xd7af).contains(cp))
}

/// `foldInPlace`: case and accents folded one unit at a time, so offsets still read the source.
pub fn fold_in_place(text: &[u16]) -> U16 {
    let mut folded = U16::with_capacity(text.len());
    for &unit in text {
        if unit >= 0x80
            && let Some(c) = char::from_u32(u32::from(unit))
        {
            let mapped: U16 = u16s(&fold_character(c));
            if mapped.len() == 1 {
                folded.push(mapped[0]);
                continue;
            }
        }
        folded.push(unit);
    }
    let lower = u16s(&js::to_lower(&js::string(&folded)));
    if lower.len() == folded.len() {
        lower
    } else {
        folded
    }
}

/// `lowerInPlace`: "İ" lowercases to two units, which would shift every offset after it.
fn lower_in_place(text: &[u16]) -> U16 {
    let lower = u16s(&js::to_lower(&js::string(text)));
    if lower.len() == text.len() {
        lower
    } else {
        fold_in_place(text)
    }
}

/// `stripCombiningAccents`: U+0300–U+036F only.
fn strip_combining_accents(word: &[u16]) -> U16 {
    word.iter()
        .copied()
        .filter(|unit| !(0x300..=0x36f).contains(unit))
        .collect()
}

fn continues_word(previous: Option<u32>, character: Option<u32>) -> bool {
    is_alnum(previous)
        || (is_letter_mark(previous) && is_alnum(character) && !is_spaceless(character))
}

/// `isWordStart`.
fn is_word_start(
    before_previous: Option<u32>,
    previous: Option<u32>,
    character: Option<u32>,
    next: Option<u32>,
) -> bool {
    let after_apostrophe = is_apostrophe(previous) && is_alnum(before_previous);
    (is_alnum(character) || is_symbol(character))
        && !after_apostrophe
        && (previous.is_none()
            || !continues_word(previous, character)
            || (is_lower(previous) && is_upper(character))
            || (is_upper(previous) && is_upper(character) && is_lower(next))
            || is_digit(previous) != is_digit(character)
            || character.is_some_and(is_cjk))
}

fn marks_continue_word(text: &[u16], end: usize) -> bool {
    let character = at(text, end as isize);
    (is_letter_mark(character) && !is_combining_accent(character))
        || (is_join_control(character) && is_alnum(at(text, end as isize + 1)))
}

fn skip_accents(text: &[u16], from: usize) -> usize {
    let mut position = from;
    while position < text.len() && is_combining_accent(Some(u32::from(text[position]))) {
        position += 1;
    }
    position
}

fn skip_accents_back(text: &[u16], from: isize) -> isize {
    let mut position = from;
    while position > 0 && is_combining_accent(at(text, position)) {
        position -= 1;
    }
    position
}

struct SearchField {
    text: U16,
    word_starts: Vec<u8>,
    accented: bool,
}

/// `foldSearchField`.
fn fold_search_field(source: &[u16]) -> SearchField {
    let mut word_starts = vec![0u8; source.len()];
    let characters = code_points(source);
    let mut before_previous = None;
    let mut previous = None;
    let mut index = 0;
    let mut next_position = 0;
    for (position, (character, length)) in characters.iter().enumerate() {
        if next_position <= position {
            next_position = position + 1;
            while next_position < characters.len()
                && is_combining_accent(Some(characters[next_position].0))
            {
                next_position += 1;
            }
        }
        let next = characters.get(next_position).map(|(cp, _)| *cp);
        if is_word_start(before_previous, previous, Some(*character), next) {
            word_starts[index] = 1;
        }
        if !is_combining_accent(Some(*character)) || previous.is_none() {
            before_previous = previous;
            previous = Some(*character);
        }
        index += length;
    }
    SearchField {
        text: fold_in_place(source),
        word_starts,
        accented: source
            .iter()
            .any(|unit| is_combining_accent(Some(u32::from(*unit)))),
    }
}

fn is_quote_or_space(unit: u16) -> bool {
    matches!(unit, 0x22 | 0x27 | 0x60 | 0x201c | 0x201d | 0x2018 | 0x2019)
        || is_space(Some(u32::from(unit)))
}

fn is_double_quote(unit: Option<u16>) -> bool {
    matches!(unit, Some(0x22 | 0x201c | 0x201d))
}

/// `unwrapQuery`.
fn unwrap_query(query: &[u16]) -> &[u16] {
    let mut start = 0;
    let mut end = query.len();
    while start < end && is_quote_or_space(query[start]) {
        start += 1;
    }
    while end > start && is_quote_or_space(query[end - 1]) {
        end -= 1;
    }
    &query[start..end]
}

/// `isExactQuery`.
fn is_exact_query(query: &[u16]) -> bool {
    let trimmed = js::trim(query);
    trimmed.len() > 2
        && is_double_quote(trimmed.first().copied())
        && is_double_quote(trimmed.last().copied())
}

/// `foldWords`.
pub fn fold_words(text: &[u16]) -> U16 {
    let folded = fold_in_place(&u16s(&js::nfc(&js::string(text))));
    js::split_spaces(&folded).join(&[u16::from(b' ')][..])
}

/// `foldSearchQuery`: folded, whitespace collapsed; an exact query keeps straight quotes.
pub fn fold_search_query(query: &str) -> String {
    let query = u16s(query);
    let words = fold_words(unwrap_query(&query));
    if !words.is_empty() && is_exact_query(&query) {
        format!("\"{}\"", js::string(&words))
    } else {
        js::string(&words)
    }
}

/// `exactPhrase`.
fn exact_phrase(normalized: &[u16]) -> Option<&[u16]> {
    (normalized.len() > 2 && normalized[0] == 0x22 && normalized[normalized.len() - 1] == 0x22)
        .then(|| &normalized[1..normalized.len() - 1])
}

fn word_end(field: &SearchField, index: usize) -> usize {
    let step = |at: usize| {
        if field.accented {
            skip_accents(&field.text, at + 1)
        } else {
            at + 1
        }
    };
    let mut end = step(index);
    while end < field.text.len()
        && field.word_starts[end] == 0
        && is_alnum(Some(u32::from(field.text[end])))
    {
        end = step(end);
    }
    end
}

/// `withinOneEdit`.
fn within_one_edit(left: &[u16], right: &[u16], swap_only: bool) -> bool {
    if left.len().abs_diff(right.len()) > usize::from(!swap_only) {
        return false;
    }
    let mut index = 0;
    while index < left.len() && index < right.len() && left[index] == right[index] {
        index += 1;
    }
    let rest_left = &left[index..];
    let rest_right = &right[index..];
    let swapped = rest_left.len() > 1
        && Some(&rest_left[0]) == rest_right.get(1)
        && Some(&rest_left[1]) == rest_right.first()
        && js::slice(rest_left, 2) == js::slice(rest_right, 2);
    if swap_only {
        return swapped;
    }
    swapped
        || rest_left == rest_right
        || js::slice(rest_left, 1) == js::slice(rest_right, 1)
        || js::slice(rest_left, 1) == rest_right
        || rest_left == js::slice(rest_right, 1)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Range {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug)]
struct TokenMatch {
    score: f64,
    start: usize,
    end: usize,
    letters: Option<Vec<Range>>,
}

/// `wordEndAt`: where `word` ends at `at` in folded `text`, skipping separate accents.
fn word_end_at(text: &[u16], word: &[u16], at_index: usize) -> Option<usize> {
    let mut end = at_index;
    let mut after_letter = false;
    for &unit in word {
        while after_letter
            && end < text.len()
            && unit != text[end]
            && is_combining_accent(Some(u32::from(text[end])))
        {
            end += 1;
        }
        if text.get(end) != Some(&unit) {
            return None;
        }
        if !is_combining_accent(Some(u32::from(text[end]))) {
            after_letter = is_alnum(Some(u32::from(text[end])));
        }
        end += 1;
    }
    Some(if after_letter {
        skip_accents(text, end)
    } else {
        end
    })
}

fn own_boundary(first: u16) -> bool {
    let first = Some(u32::from(first));
    !is_alnum(first) && !is_symbol(first)
}

/// `matchToken`.
fn match_token(
    field: &SearchField,
    token: &[u16],
    typos: bool,
    is_primary: bool,
    mid_word: bool,
) -> Option<TokenMatch> {
    if token.is_empty() {
        return None;
    }
    let text = &field.text;
    let mut best: Option<TokenMatch> = None;
    let needle: &[u16] = if field.accented { &token[..1] } else { token };
    let mut found = js::index_of(text, needle, 0);
    while let Some(index) = found {
        found = js::index_of(text, needle, index + 1);
        let end = if field.accented {
            word_end_at(text, token, index)
        } else {
            Some(index + token.len())
        };
        let Some(end) = end else { continue };
        if field.word_starts[index] == 1 || own_boundary(token[0]) {
            let whole = end >= text.len()
                || (!marks_continue_word(text, end)
                    && (field.word_starts[end] == 1 || !is_alnum(at(text, end as isize))));
            let mut run_end = index + token.len();
            let mut at_index = end;
            while at_index < text.len()
                && (is_alnum(at(text, at_index as isize)) || marks_continue_word(text, at_index))
            {
                at_index = if field.accented {
                    skip_accents(text, at_index + 1)
                } else {
                    at_index + 1
                };
                run_end += 1;
            }
            #[allow(clippy::cast_precision_loss)]
            let score = if whole {
                WHOLE_WORD
            } else {
                0.7 + (0.2 * token.len() as f64) / (run_end - index) as f64
            };
            if best.as_ref().is_none_or(|best| score > best.score) {
                best = Some(TokenMatch {
                    score,
                    start: index,
                    end,
                    letters: None,
                });
            }
            if score == WHOLE_WORD {
                return best;
            }
        } else if mid_word && token.len() >= 4 && best.is_none() {
            best = Some(TokenMatch {
                score: MID_WORD,
                start: index,
                end,
                letters: None,
            });
        }
    }
    if best.as_ref().is_none_or(|best| best.score <= MID_WORD)
        && is_primary
        && let Some(joined) = match_joined_words(field, token)
    {
        return Some(joined);
    }
    if best.as_ref().is_some_and(|best| best.score > MID_WORD) || !typos || token.len() < 3 {
        return best;
    }
    let token_is_word = code_points(token)
        .iter()
        .any(|(cp, _)| is_letter(Some(*cp)));
    if token_is_word {
        let next = |at_index: usize| {
            if field.accented {
                skip_accents(text, at_index + 1)
            } else {
                at_index + 1
            }
        };
        for index in 0..text.len() {
            if field.word_starts[index] == 0 {
                continue;
            }
            let first = text[index];
            let first_letter_kept = first == token[0]
                || (token.len() > 3
                    && first == token[1]
                    && text.get(next(index)) == Some(&token[0]));
            if !first_letter_kept {
                continue;
            }
            let mut word = vec![first];
            let mut ends = vec![next(index)];
            let mut at_index = ends[0];
            while at_index < text.len() && is_alnum(Some(u32::from(text[at_index]))) {
                word.push(text[at_index]);
                at_index = next(at_index);
                ends.push(at_index);
            }
            let short = token.len() <= 4;
            let lengths: Vec<usize> = if short {
                vec![token.len(), token.len() + 1]
            } else {
                vec![token.len(), token.len() - 1, token.len() + 1]
            };
            for length in lengths {
                if length > word.len() {
                    continue;
                }
                if within_one_edit(token, &word[..length], short && length == token.len()) {
                    return Some(TokenMatch {
                        score: TYPO,
                        start: index,
                        end: ends[length - 1],
                        letters: None,
                    });
                }
            }
        }
    }
    best
}

/// `matchJoinedWords`.
fn match_joined_words(field: &SearchField, token: &[u16]) -> Option<TokenMatch> {
    let text = &field.text;
    let prefix_end = |at_index: usize, end: usize, rest: &[u16]| -> Option<usize> {
        if !field.accented {
            return (rest.len() <= end.saturating_sub(at_index)
                && end >= at_index
                && js::slice(text, at_index).starts_with(rest))
            .then_some(at_index + rest.len());
        }
        word_end_at(text, rest, at_index).filter(|match_end| *match_end <= end)
    };
    let plain_word = |start: usize, end: usize| -> U16 {
        let slice = &text[start.min(text.len())..end.min(text.len())];
        if field.accented {
            slice
                .iter()
                .copied()
                .filter(|unit| !is_combining_accent(Some(u32::from(*unit))))
                .collect()
        } else {
            slice.to_vec()
        }
    };
    let first_word_start = field.word_starts.iter().position(|start| *start == 1);
    let mut found = js::index_of(text, &token[..1], 0);
    while let Some(start) = found {
        found = js::index_of(text, &token[..1], start + 1);
        if field.word_starts[start] == 0 {
            continue;
        }
        let mut runs: Vec<Range> = Vec::new();
        let mut at_index = start;
        let mut rest: U16 = token.to_vec();
        while !rest.is_empty() && at_index < text.len() {
            let end = word_end(field, at_index);
            let match_end = prefix_end(at_index, end, &rest);
            let word = if match_end.is_none() {
                plain_word(at_index, end)
            } else {
                U16::new()
            };
            if let Some(match_end) = match_end {
                runs.push(Range {
                    start: at_index,
                    end: match_end,
                });
                rest.clear();
            } else if rest.starts_with(&word) {
                runs.push(Range {
                    start: at_index,
                    end,
                });
                rest = rest[word.len()..].to_vec();
                at_index = end;
                let ends_after_apostrophe = text.get(at_index) == Some(&0x27)
                    && at_index + 1 < text.len()
                    && prefix_end(at_index + 1, word_end(field, at_index + 1), &rest).is_some();
                if ends_after_apostrophe {
                    at_index += 1;
                } else {
                    while at_index < text.len() && field.word_starts[at_index] == 0 {
                        at_index += 1;
                    }
                }
            } else {
                break;
            }
        }
        let Some(last) = runs.last().copied() else {
            continue;
        };
        if !rest.is_empty() || runs.len() < 2 {
            continue;
        }
        if last.end == word_end(field, last.start)
            || plain_word(last.start, last.end).len() >= 3
            || Some(start) == first_word_start
            || runs[..runs.len() - 1]
                .iter()
                .all(|run| plain_word(run.start, run.end).len() >= 3)
        {
            return Some(TokenMatch {
                score: JOINED_WORDS,
                start,
                end: last.end,
                letters: Some(runs),
            });
        }
    }
    None
}

#[derive(Clone, Default)]
struct WeightedField {
    value: U16,
    weight: f64,
    whole_words: bool,
    keyword: bool,
    context: bool,
    mid_word: bool,
}

#[derive(Clone, Debug)]
struct FieldsMatch {
    quality: f64,
    whole_words: bool,
    strong: bool,
    primary_ranges: Vec<Range>,
}

fn merge_ranges(ranges: &[Range]) -> Vec<Range> {
    let mut sorted = ranges.to_vec();
    sorted.sort_by_key(|range| range.start);
    let mut merged: Vec<Range> = Vec::new();
    for range in sorted {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
            continue;
        }
        merged.push(range);
    }
    merged
}

fn is_filler(token: &[u16]) -> bool {
    FILLER_WORDS.iter().any(|filler| u16s(filler) == token)
}

/// `queryTokens`.
fn query_tokens(normalized: &[u16]) -> (Vec<U16>, bool) {
    let tokens: Vec<U16> = normalized
        .split(|unit| *unit == u16::from(b' '))
        .filter(|token| !token.is_empty())
        .map(<[u16]>::to_vec)
        .collect();
    let filler_optional = tokens.iter().any(|token| !is_filler(token));
    (tokens, filler_optional)
}

/// `findWholePhrase`.
fn find_whole_phrase(field: &SearchField, words: &[U16]) -> Option<Range> {
    let text = &field.text;
    let first = &words[0];
    let own = own_boundary(first[0]);
    let mut found = js::index_of(text, &first[..1], 0);
    while let Some(start) = found {
        found = js::index_of(text, &first[..1], start + 1);
        if field.word_starts[start] == 0 && !own {
            continue;
        }
        let mut end = word_end_at(text, first, start);
        for word in &words[1..] {
            let Some(current) = end else { break };
            let mut separator = current;
            while separator < text.len() && is_combining_accent(Some(u32::from(text[separator]))) {
                separator += 1;
            }
            let mut next = separator;
            while next < text.len() && is_space(Some(u32::from(text[next]))) {
                next += 1;
            }
            end = if next > separator {
                word_end_at(text, word, next)
            } else {
                None
            };
        }
        let Some(mut end) = end else { continue };
        while end < text.len() && is_combining_accent(Some(u32::from(text[end]))) {
            end += 1;
        }
        let ends_word = end >= text.len()
            || (!marks_continue_word(text, end)
                && (field.word_starts[end] == 1 || !is_alnum(Some(u32::from(text[end])))));
        if ends_word {
            return Some(Range { start, end });
        }
    }
    None
}

/// `matchExactPhrase`.
fn match_exact_phrase(phrase: &[u16], fields: &[WeightedField]) -> Option<FieldsMatch> {
    let words: Vec<U16> = phrase
        .split(|unit| *unit == u16::from(b' '))
        .filter(|word| !word.is_empty())
        .map(<[u16]>::to_vec)
        .collect();
    if words.is_empty() {
        return None;
    }
    let mut best: f64 = 0.0;
    let mut primary_range = None;
    let mut primary_length = 0;
    for (position, weighted) in fields.iter().enumerate() {
        if weighted.value.is_empty() {
            continue;
        }
        let field = fold_search_field(&weighted.value);
        if position == 0 {
            primary_length = field.text.len();
        }
        let Some(range) = find_whole_phrase(&field, &words) else {
            continue;
        };
        best = best.max(weighted.weight);
        if position == 0 {
            primary_range = Some(range);
        }
    }
    if best == 0.0 {
        return None;
    }
    if primary_length == 0 && !fields[0].value.is_empty() {
        primary_length = fold_search_field(&fields[0].value).text.len();
    }
    let whole_name =
        primary_range.is_some_and(|range| range.start == 0 && range.end == primary_length);
    let bonus = if whole_name {
        WHOLE_NAME - WHOLE_WORD
    } else if primary_range.is_some() && words.len() > 1 {
        0.25
    } else {
        0.0
    };
    Some(FieldsMatch {
        quality: best + bonus,
        whole_words: best >= WHOLE_WORD,
        strong: true,
        primary_ranges: primary_range.into_iter().collect(),
    })
}

/// `matchSearchFields`.
fn match_search_fields(
    normalized: &[u16],
    fields: &[WeightedField],
    typos: bool,
) -> Option<FieldsMatch> {
    if normalized.is_empty() {
        return None;
    }
    if let Some(phrase) = exact_phrase(normalized) {
        return match_exact_phrase(phrase, fields);
    }
    let primary_value = fields
        .first()
        .filter(|field| !field.value.is_empty())
        .map(|field| field.value.clone());
    let primary = primary_value.as_deref().map(fold_search_field);
    let (tokens, filler_optional) = query_tokens(normalized);
    if tokens.is_empty() {
        return None;
    }
    let prepared: Vec<Option<SearchField>> = fields
        .iter()
        .map(|field| (!field.value.is_empty()).then(|| fold_search_field(&field.value)))
        .collect();
    let mut primary_ranges = Vec::new();
    let mut total = 0.0;
    let mut counted = 0.0;
    let mut not_whole = false;
    let mut strong = true;
    for token in &tokens {
        let mut best: f64 = 0.0;
        let mut best_primary: Option<TokenMatch> = None;
        let mut at_word_start = false;
        for (weighted, field) in fields.iter().zip(&prepared) {
            let Some(field) = field else { continue };
            // Fields fold through one cache keyed by their text, so a field with the title's
            // text is the title's own object.
            let is_primary = primary_value.as_ref() == Some(&weighted.value);
            if best >= weighted.weight && !is_primary && at_word_start {
                continue;
            }
            let field_typos = typos && !weighted.keyword;
            let Some(found) = match_token(field, token, field_typos, is_primary, weighted.mid_word)
            else {
                continue;
            };
            let floor = if weighted.whole_words {
                WHOLE_WORD
            } else if weighted.keyword {
                0.7
            } else {
                0.0
            };
            if found.score < floor {
                continue;
            }
            if found.score >= 0.7 && !weighted.context {
                at_word_start = true;
            }
            if found.score * weighted.weight > best {
                best = found.score * weighted.weight;
            }
            if is_primary {
                best_primary = Some(found);
            }
        }
        if best == 0.0 {
            if filler_optional && is_filler(token) {
                continue;
            }
            return None;
        }
        strong &= at_word_start;
        if let Some(found) = best_primary {
            match found.letters {
                Some(letters) => primary_ranges.extend(letters),
                None => primary_ranges.push(Range {
                    start: found.start,
                    end: found.end,
                }),
            }
        }
        total += best;
        counted += 1.0;
        if is_filler(token) {
            not_whole |= !filler_optional;
        } else {
            not_whole |= token.len() < PICK_PREFIX_MIN_LENGTH || best < WHOLE_WORD;
        }
    }
    let mut quality = total / counted;
    if let Some(primary) = &primary {
        if primary.accented {
            let exact = word_end_at(&primary.text, normalized, 0) == Some(primary.text.len());
            let mut start = if !exact && tokens.len() > 1 {
                js::index_of(&primary.text, &normalized[..1], 0)
            } else {
                None
            };
            while let Some(found) = start {
                if word_end_at(&primary.text, normalized, found).is_some() {
                    break;
                }
                start = js::index_of(&primary.text, &normalized[..1], found + 1);
            }
            quality += if exact {
                WHOLE_NAME - WHOLE_WORD
            } else if start.is_some() {
                0.25
            } else {
                0.0
            };
        } else if primary.text == normalized {
            quality += WHOLE_NAME - WHOLE_WORD;
        } else if tokens.len() > 1 && js::index_of(&primary.text, normalized, 0).is_some() {
            quality += 0.25;
        }
    }
    Some(FieldsMatch {
        quality,
        whole_words: !not_whole,
        strong,
        primary_ranges: merge_ranges(&primary_ranges),
    })
}

// ---- Messages ----------------------------------------------------------------------------

const MESSAGE_TOKEN_MIN_LENGTH: usize = 3;
pub const EXACT_PHRASE_GAP: usize = 16;
pub const PHRASE_WORD_ACCENTS: usize = 3;
const MESSAGE_PHRASE_BONUS: f64 = 0.25;
const MESSAGE_NEAR_BONUS: f64 = 0.1;
const MESSAGE_NEAR_SPAN: usize = 60;
const MESSAGE_WORD_START_LENGTH: usize = 4;
const MESSAGE_PREFIX: f64 = 0.8;

pub struct MessageTokens {
    pub long: Vec<U16>,
    pub short: Vec<U16>,
    pub words: Vec<U16>,
    pub exact: bool,
}

fn straighten_apostrophes(text: &[u16]) -> U16 {
    text.iter()
        .map(|unit| match unit {
            0x2018 | 0x2019 => 0x27,
            other => *other,
        })
        .collect()
}

/// `messageSearchTokens`.
pub fn message_search_tokens(query: &str) -> MessageTokens {
    let query16 = u16s(query);
    let unwrapped = straighten_apostrophes(unwrap_query(&query16));
    let lowered = js::to_lower(&js::nfc(&js::string(&unwrapped)));
    let tokens = js::split_spaces(&u16s(&lowered));
    let searchable = |token: &U16| {
        let length = code_points(token).len();
        length >= MESSAGE_TOKEN_MIN_LENGTH || (length == 2 && has_cjk_word(token))
    };
    MessageTokens {
        long: tokens
            .iter()
            .filter(|token| searchable(token))
            .cloned()
            .collect(),
        short: tokens
            .iter()
            .filter(|token| !searchable(token))
            .cloned()
            .collect(),
        words: tokens.clone(),
        exact: is_exact_query(&query16),
    }
}

/// `accentedWordPattern`: the word's code points with dropped accents allowed between them.
fn accented_word_elements(word: &[u16]) -> Vec<Element> {
    let mut elements = Vec::new();
    for (index, (cp, _)) in code_points(word).into_iter().enumerate() {
        if index > 0 {
            elements.push(Element::Inside);
        }
        elements.push(Element::Literal(cp));
    }
    elements
}

/// `wordsTogether`.
fn words_together(words: &[U16], exact: bool) -> Option<Pattern> {
    if words.len() < 2 || words.iter().any(Vec::is_empty) {
        return None;
    }
    let mut elements = Vec::new();
    if !exact {
        elements.push(Element::NotAfterAlnum);
    }
    for (index, word) in words.iter().enumerate() {
        if index > 0 {
            elements.push(Element::Accents(Some(PHRASE_WORD_ACCENTS)));
            if exact {
                elements.push(Element::NoBlankLine);
                elements.push(Element::Spaces(EXACT_PHRASE_GAP));
            } else {
                elements.push(Element::ParagraphGap);
            }
        }
        elements.extend(accented_word_elements(word));
    }
    if exact {
        elements.push(Element::Accents(None));
    } else {
        elements.push(Element::Accents(Some(PHRASE_WORD_ACCENTS)));
        elements.push(Element::NotBeforeWord);
    }
    Some(Pattern {
        elements,
        ignore_case: true,
    })
}

fn starts_word_at(text: &[u16], index: usize) -> bool {
    let character = at(text, index as isize);
    if !is_alnum(character) && !is_symbol(character) {
        return true;
    }
    let previous_index = skip_accents_back(text, index as isize - 1);
    is_word_start(
        at(text, skip_accents_back(text, previous_index - 1)),
        at(text, previous_index),
        character,
        at(text, skip_accents(text, index + 1) as isize),
    )
}

/// `makeWordEndCheck`.
struct WordEndCheck<'a> {
    text: &'a [u16],
    run: (isize, isize),
}

impl<'a> WordEndCheck<'a> {
    fn new(text: &'a [u16]) -> Self {
        Self { text, run: (0, -1) }
    }

    fn is_accent(&self, index: isize) -> bool {
        is_combining_accent(at(self.text, index))
    }

    fn ends_word_at(&mut self, end: usize) -> bool {
        let text = self.text;
        let end_i = end as isize;
        if !self.is_accent(end_i) && !self.is_accent(end_i - 1) {
            return end >= text.len()
                || (!marks_continue_word(text, end)
                    && (!is_alnum(at(text, end_i)) || starts_word_at(text, end)));
        }
        if end_i < self.run.0 || end_i > self.run.1 {
            let mut start = end_i;
            while self.is_accent(start - 1) {
                start -= 1;
            }
            let mut after = end_i;
            while self.is_accent(after) {
                after += 1;
            }
            self.run = (start, after);
        }
        let (run_start, run_end) = self.run;
        let next = at(text, run_end);
        if next.is_none() {
            return true;
        }
        if marks_continue_word(text, run_end as usize) {
            return false;
        }
        if !is_alnum(next) {
            return true;
        }
        is_word_start(
            at(text, run_start - 2),
            at(text, run_start - 1),
            next,
            at(text, run_end + 1),
        )
    }
}

/// Whether `text` is a commit SHA or UUID part: seven or more hex characters with a digit.
fn is_hex_id(text: &[u16]) -> bool {
    text.len() >= 7
        && text
            .iter()
            .all(|unit| u8::try_from(*unit).is_ok_and(|byte| byte.is_ascii_hexdigit()))
        && text.iter().any(|unit| (0x30..=0x39).contains(unit))
}

/// `makeInteriorHexHitCheck`.
struct InteriorHexCheck<'a> {
    text: &'a [u16],
    run: (usize, isize, bool),
}

impl<'a> InteriorHexCheck<'a> {
    fn new(text: &'a [u16]) -> Self {
        Self {
            text,
            run: (0, -1, false),
        }
    }

    fn is_interior(&mut self, index: usize, hit_end: usize) -> bool {
        let text = self.text;
        if hit_end as isize > self.run.1 {
            let mut start = index;
            while start > 0 && is_alnum(Some(u32::from(text[start - 1]))) {
                start -= 1;
            }
            let mut end = hit_end;
            while end < text.len() && is_alnum(Some(u32::from(text[end]))) {
                end += 1;
            }
            self.run = (
                start,
                end as isize,
                is_hex_id(&text[start.min(text.len())..end.min(text.len())]),
            );
        }
        self.run.2 && self.run.0 < index
    }
}

enum TokenSearch<'a> {
    Literal(&'a [u16]),
    Pattern(&'a Pattern),
}

/// `tokenHits`.
fn token_hits(searched: &[u16], token: &TokenSearch<'_>) -> Vec<Range> {
    let mut hits = Vec::new();
    match token {
        TokenSearch::Literal(token) => {
            let mut found = js::index_of(searched, token, 0);
            while let Some(index) = found {
                hits.push(Range {
                    start: index,
                    end: index + token.len(),
                });
                found = js::index_of(searched, token, index + 1);
            }
        }
        TokenSearch::Pattern(pattern) => {
            let mut from = 0;
            while let Some((start, end)) = pattern.exec(searched, from) {
                hits.push(Range { start, end });
                from = start + code_point_at(searched, start).map_or(1, js::cp_len);
            }
        }
    }
    hits
}

struct TokenFound {
    at: Vec<usize>,
    quality: f64,
}

/// `findMessageToken`.
fn find_message_token(
    text: &[u16],
    folded: &[u16],
    token: &TokenSearch<'_>,
    first_only: bool,
) -> Option<TokenFound> {
    let mut quality = 0.0;
    let mut positions: Vec<usize> = Vec::new();
    let mut hex = InteriorHexCheck::new(text);
    let mut ends = WordEndCheck::new(text);
    for Range { start, end } in token_hits(folded, token) {
        if hex.is_interior(start, end) {
            continue;
        }
        let found = if !starts_word_at(text, start) {
            MID_WORD
        } else if ends.ends_word_at(end) {
            1.0
        } else {
            MESSAGE_PREFIX
        };
        if found > quality {
            quality = found;
            positions = vec![start];
            if first_only && quality == 1.0 {
                return Some(TokenFound {
                    at: positions,
                    quality,
                });
            }
        } else if !first_only && found == quality {
            positions.push(start);
        }
    }
    (!positions.is_empty()).then_some(TokenFound {
        at: positions,
        quality,
    })
}

const FENCE: &str = r"^ {0,3}(`{3,}|~{3,})";

static FENCE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(FENCE).expect("fence"));

fn is_heading_line(line: &[u16]) -> bool {
    let mut index = 0;
    while index < 3 && line.get(index) == Some(&0x20) {
        index += 1;
    }
    let hashes_start = index;
    while line.get(index) == Some(&0x23) {
        index += 1;
    }
    let hashes = index - hashes_start;
    (1..=6).contains(&hashes) && (index == line.len() || is_space(at(line, index as isize)))
}

/// `headingLineEnds`.
fn heading_line_ends(text: &[u16]) -> Vec<usize> {
    let mut ends = Vec::new();
    let mut fence = String::new();
    let mut start = 0;
    for line in text.split(|unit| *unit == 0x0a) {
        let line_text = js::string(line);
        let opener = FENCE_RE
            .captures(&line_text)
            .and_then(|captures| captures.get(1))
            .map(|found| found.as_str().to_owned());
        if !fence.is_empty() {
            if let Some(opener) = opener
                && opener.as_bytes()[0] == fence.as_bytes()[0]
                && opener.len() >= fence.len()
            {
                fence.clear();
            }
        } else if let Some(opener) = opener {
            fence = opener;
        } else if is_heading_line(line) {
            ends.push(start + line.len());
        }
        start += line.len() + 1;
    }
    ends
}

/// `findPhrase`.
fn find_phrase(text: &[u16], searched: &[u16], pattern: &Pattern, from: usize) -> Option<Range> {
    let mut ends = WordEndCheck::new(text);
    let mut heading_ends: Option<Vec<usize>> = None;
    let mut last_index = from;
    while let Some((start, end)) = pattern.exec(searched, last_index) {
        let crosses_heading = |heading_ends: &mut Option<Vec<usize>>| {
            let mut index = js::index_of(text, &[0x0a], start);
            while let Some(newline) = index {
                if newline >= end {
                    break;
                }
                if heading_ends
                    .get_or_insert_with(|| heading_line_ends(text))
                    .contains(&newline)
                {
                    return true;
                }
                index = js::index_of(text, &[0x0a], newline + 1);
            }
            false
        };
        if starts_word_at(text, start)
            && ends.ends_word_at(end)
            && !crosses_heading(&mut heading_ends)
        {
            return Some(Range { start, end });
        }
        last_index = start + code_point_at(searched, start).map_or(1, js::cp_len);
    }
    None
}

/// `messagePhraseFinder`.
struct PhraseFinder {
    phrase: Option<Pattern>,
    folded_phrase: Option<Pattern>,
    query_non_ascii: bool,
}

impl PhraseFinder {
    fn new(query: &str) -> Self {
        let tokens = message_search_tokens(query);
        let folded_words: Vec<U16> = tokens
            .words
            .iter()
            .map(|word| strip_combining_accents(&fold_in_place(word)))
            .collect();
        Self {
            phrase: words_together(&tokens.words, tokens.exact),
            folded_phrase: words_together(&folded_words, tokens.exact),
            query_non_ascii: js::non_ascii(&u16s(query)),
        }
    }

    fn find(&self, text: &[u16], plain: &[u16], folded: &mut dyn FnMut() -> U16) -> Option<Range> {
        if let Some(phrase) = &self.phrase
            && let Some(found) = find_phrase(text, &straighten_apostrophes(plain), phrase, 0)
        {
            return Some(found);
        }
        let folded_phrase = self.folded_phrase.as_ref()?;
        if !(self.query_non_ascii || js::non_ascii(text)) {
            return None;
        }
        find_phrase(text, &straighten_apostrophes(&folded()), folded_phrase, 0)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MessageMatch {
    pub quality: f64,
    pub offset: usize,
}

struct MatcherToken {
    token: U16,
    folded: U16,
    accented: Pattern,
    non_ascii: bool,
    must_start_word: bool,
    grades: bool,
}

/// `messageMatcher`: grades messages against a query.
pub struct MessageMatcher {
    tokens: Vec<MatcherToken>,
    long_count: usize,
    short_count: usize,
    words_count: usize,
    exact: bool,
    together: PhraseFinder,
}

impl MessageMatcher {
    pub fn new(query: &str) -> Self {
        let tokens = message_search_tokens(query);
        let matcher_tokens = tokens
            .long
            .iter()
            .chain(&tokens.short)
            .map(|token| {
                let folded = strip_combining_accents(&fold_in_place(token));
                MatcherToken {
                    accented: Pattern {
                        elements: accented_word_elements(&folded),
                        ignore_case: false,
                    },
                    non_ascii: js::non_ascii(token),
                    must_start_word: code_points(token).len() < MESSAGE_WORD_START_LENGTH,
                    grades: tokens.long.contains(token),
                    token: token.clone(),
                    folded,
                }
            })
            .collect();
        Self {
            tokens: matcher_tokens,
            long_count: tokens.long.len(),
            short_count: tokens.short.len(),
            words_count: tokens.words.len(),
            exact: tokens.exact,
            together: PhraseFinder::new(query),
        }
    }

    pub fn grade(&self, text: &[u16]) -> Option<MessageMatch> {
        let plain = lower_in_place(text);
        let mut folded: Option<U16> = None;
        let mut quality: f64 = 1.0;
        let mut positions: Vec<Vec<usize>> = Vec::new();
        let mut decomposed: Option<bool> = None;
        let single = self.tokens.len() == 1;
        let text_non_ascii = js::non_ascii(text);
        for token in &self.tokens {
            let mut found =
                find_message_token(text, &plain, &TokenSearch::Literal(&token.token), single);
            if found.as_ref().is_none_or(|found| found.quality != 1.0)
                && !token.folded.is_empty()
                && (token.non_ascii || text_non_ascii)
            {
                let folded_text = folded.get_or_insert_with(|| fold_in_place(text)).clone();
                let has_decomposed = *decomposed.get_or_insert_with(|| {
                    text.iter()
                        .any(|unit| is_dropped_accent(Some(u32::from(*unit))))
                });
                let search = if has_decomposed {
                    TokenSearch::Pattern(&token.accented)
                } else {
                    TokenSearch::Literal(&token.folded)
                };
                let folded_found = find_message_token(text, &folded_text, &search, single);
                if let Some(folded_found) = folded_found
                    && found
                        .as_ref()
                        .is_none_or(|found| folded_found.quality >= found.quality)
                {
                    found = Some(folded_found);
                }
            }
            let found = found?;
            if found.quality == MID_WORD && token.must_start_word {
                return None;
            }
            if token.grades {
                quality = quality.min(found.quality);
            }
            positions.push(found.at);
        }
        let together = self.together.find(text, &plain, &mut || {
            folded.get_or_insert_with(|| fold_in_place(text)).clone()
        });
        if let Some(together) = together {
            return Some(MessageMatch {
                quality: quality + MESSAGE_PHRASE_BONUS,
                offset: together.start,
            });
        }
        if self.exact && (self.words_count > 1 || quality < 1.0) {
            return None;
        }
        let near = shortest_span(&positions);
        Some(MessageMatch {
            quality: if self.long_count > 1 && near.1 <= MESSAGE_NEAR_SPAN as f64 {
                quality + MESSAGE_NEAR_BONUS
            } else {
                quality
            },
            offset: if self.short_count > 0
                && self.long_count > 0
                && near.1 > MESSAGE_NEAR_SPAN as f64
            {
                shortest_span(&positions[..self.long_count]).0
            } else {
                near.0
            },
        })
    }
}

/// `shortestSpan`: (start, length).
#[allow(clippy::cast_precision_loss)]
fn shortest_span(places: &[Vec<usize>]) -> (usize, f64) {
    let mut hits: Vec<(usize, usize)> = places
        .iter()
        .enumerate()
        .flat_map(|(word, at)| at.iter().map(move |index| (*index, word)))
        .collect();
    hits.sort_by_key(|hit| hit.0);
    let mut counts = vec![0usize; places.len()];
    let mut covered = 0;
    let mut best = (hits.first().map_or(0, |hit| hit.0), f64::INFINITY);
    let mut left = 0;
    for hit in &hits {
        counts[hit.1] += 1;
        if counts[hit.1] == 1 {
            covered += 1;
        }
        while covered == places.len() {
            let first = hits[left];
            let length = (hit.0 - first.0) as f64;
            if length < best.1 {
                best = (first.0, length);
            }
            counts[first.1] -= 1;
            if counts[first.1] == 0 {
                covered -= 1;
            }
            left += 1;
        }
    }
    best
}

pub fn is_message_phrase_match(quality: f64) -> bool {
    quality >= 1.0 + MESSAGE_PHRASE_BONUS
}

// ---- Threads -----------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Pick {
    pub query: String,
    pub at: f64,
}

#[derive(Clone, Debug)]
pub struct Opens {
    pub opened_at: f64,
    pub scored_at: Option<f64>,
    pub score: f64,
    pub picks: Vec<Pick>,
}

#[derive(Clone, Debug)]
pub struct SubjectPullRequest {
    pub number: String,
    pub title: Option<String>,
    pub references: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SubjectIssue {
    pub display_key: String,
    pub scope: String,
    pub url: String,
}

/// `ThreadSearchSubject`.
#[derive(Clone, Debug, Default)]
pub struct Subject {
    pub id: Option<String>,
    pub title: String,
    pub branch: Option<String>,
    pub project_title: Option<String>,
    pub environment_label: Option<String>,
    pub pull_requests: Vec<SubjectPullRequest>,
    pub issues: Vec<SubjectIssue>,
    /// `None` is JS `null`; NaN stays NaN.
    pub activity_at: Option<f64>,
    pub opens: Option<Opens>,
    pub untouched_automated: bool,
    pub settled: bool,
    pub pinned: bool,
}

fn decay(age_ms: f64) -> f64 {
    2f64.powf(-js::js_max(0.0, age_ms) / HALF_LIFE_MS)
}

const USE_BOOST_LIMIT: f64 = 2.5;
const UNTOUCHED_AUTOMATED_BOOST: f64 = 0.65;
const PINNED_BOOST: f64 = 0.15;
const SETTLED_PENALTY: f64 = 0.15;

/// `threadUse`.
fn thread_use(thread: &Subject, now: f64) -> f64 {
    if thread.untouched_automated {
        return UNTOUCHED_AUTOMATED_BOOST;
    }
    let recency = thread.activity_at.map_or(0.0, |at| decay(now - at));
    let opens = thread.opens.as_ref().map_or(0.0, |opens| {
        opens.score * decay(now - opens.scored_at.unwrap_or(opens.opened_at))
    });
    let lifecycle = (if thread.pinned { PINNED_BOOST } else { 0.0 })
        - (if thread.settled { SETTLED_PENALTY } else { 0.0 });
    1.0 + recency + 0.5 * (1.0 + opens).log2() + lifecycle
}

fn thread_usage_boost(thread: &Subject, now: f64) -> f64 {
    js::js_min(USE_BOOST_LIMIT, thread_use(thread, now))
}

const REFERENCE_PREFIX_MIN: usize = 8;

/// `matchReference`.
fn match_reference(normalized: &[u16], thread: &Subject) -> bool {
    if normalized.len() < REFERENCE_PREFIX_MIN {
        return false;
    }
    let anywhere = code_points(normalized)
        .iter()
        .any(|(cp, _)| is_digit(Some(*cp)));
    let not_cut = |text: &[u16], end: usize| !is_digit(at(text, end as isize));
    let matches = |reference: &str| {
        let folded = u16s(&js::to_lower(reference));
        let found = js::index_of(&folded, normalized, 0);
        if anywhere {
            found.is_some_and(|found| not_cut(&folded, found + normalized.len()))
                || (normalized.starts_with(&folded) && not_cut(normalized, folded.len()))
        } else {
            found == Some(0)
        }
    };
    thread
        .id
        .as_deref()
        .is_some_and(|id| !id.is_empty() && matches(id))
        || thread
            .pull_requests
            .iter()
            .any(|pull_request| pull_request.references.iter().any(|r| matches(r)))
}

const LINE: &str = r"[^\n\r\x{2028}\x{2029}]";
const ITEM_ROUTE: &str = r"/(?:pulls?|pull-requests|issues?|merge_requests)/(?:[0-9]+|[a-z][a-z0-9_]*-[0-9]+)(?=[/?#]|$)";

static NUMBER_QUERY: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"^(?:(pr|pull request|pull|issue){WS}*)?#?{WS}*([0-9]+)$"
    ))
});
static ISSUE_KEY: LazyLock<Regex> = LazyLock::new(|| regex(r"^[a-z][a-z0-9_]*-[0-9]+$"));
static SCOPED: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^[A-Za-z0-9_.-]+(?:/[A-Za-z0-9_.-]+)+#[0-9]+$"));
static LINK: LazyLock<Regex> = LazyLock::new(|| {
    let not_space_or_slash = &format!("{}/]", &NOT_WS[..NOT_WS.len() - 1]);
    regex(&format!(
        r"^(?:https?://{not_space_or_slash}+|{not_space_or_slash}+\.{not_space_or_slash}+)/{NOT_WS}+$"
    ))
});
static HAS_ITEM_ROUTE: LazyLock<Regex> = LazyLock::new(|| regex(ITEM_ROUTE));
static THROUGH_LAST_ITEM_ROUTE: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!("^{LINE}*{ITEM_ROUTE}")));
static SCHEME: LazyLock<Regex> = LazyLock::new(|| regex(r"^https?://"));
static QUERY_OR_HASH: LazyLock<Regex> = LazyLock::new(|| regex(&format!(r"[?#]{LINE}*$")));
static TRAILING_SLASHES: LazyLock<Regex> = LazyLock::new(|| regex(r"/+$"));

fn is_match(pattern: &Regex, text: &str) -> bool {
    pattern.is_match(text).unwrap_or(false)
}

fn replace_first(pattern: &Regex, text: &str, with: &str) -> String {
    pattern.replace(text, with).into_owned()
}

/// `canonicalLink`.
fn canonical_link(link: &str) -> String {
    let bare = js::to_lower(link);
    let bare = replace_first(&SCHEME, &bare, "");
    let bare = replace_first(&QUERY_OR_HASH, &bare, "");
    let bare = replace_first(&TRAILING_SLASHES, &bare, "");
    THROUGH_LAST_ITEM_ROUTE
        .find(&bare)
        .ok()
        .flatten()
        .map_or(bare.clone(), |found| found.as_str().to_owned())
}

#[derive(PartialEq, Clone, Copy)]
enum ItemKind {
    PullRequest,
    Issue,
}

enum LinkedItemQuery {
    Key { kind: Option<ItemKind>, key: String },
    Scoped(String),
    Link(String),
}

/// `parseLinkedItemQuery`.
fn parse_linked_item_query(normalized: &[u16]) -> Option<LinkedItemQuery> {
    let query = js::string(js::trim(exact_phrase(normalized).unwrap_or(normalized)));
    if let Ok(Some(captures)) = NUMBER_QUERY.captures(&query) {
        let kind = captures.get(1).map(|kind| {
            if kind.as_str() == "issue" {
                ItemKind::Issue
            } else {
                ItemKind::PullRequest
            }
        });
        return Some(LinkedItemQuery::Key {
            kind,
            key: captures.get(2).map(|key| key.as_str().to_owned())?,
        });
    }
    if is_match(&ISSUE_KEY, &query) {
        return Some(LinkedItemQuery::Key {
            kind: Some(ItemKind::Issue),
            key: query,
        });
    }
    if is_match(&SCOPED, &query) && !(is_match(&LINK, &query) && is_match(&HAS_ITEM_ROUTE, &query))
    {
        return Some(LinkedItemQuery::Scoped(query));
    }
    if is_match(&LINK, &query) {
        return Some(LinkedItemQuery::Link(canonical_link(&query)));
    }
    None
}

/// `linkedItemHint`, as whether there is one.
fn linked_item(normalized: &[u16], thread: &Subject) -> bool {
    if thread.pull_requests.is_empty() && thread.issues.is_empty() {
        return false;
    }
    let Some(query) = parse_linked_item_query(normalized) else {
        return false;
    };
    let names = |key: &str, kind: ItemKind, references: &[String]| match &query {
        LinkedItemQuery::Key {
            kind: query_kind,
            key: query_key,
        } => query_key == key && query_kind.unwrap_or(kind) == kind,
        LinkedItemQuery::Scoped(scoped) => references
            .iter()
            .any(|reference| js::to_lower(reference) == *scoped),
        LinkedItemQuery::Link(link) => references
            .iter()
            .any(|reference| canonical_link(reference) == *link),
    };
    for pull_request in &thread.pull_requests {
        if names(
            &pull_request.number,
            ItemKind::PullRequest,
            &pull_request.references,
        ) {
            return true;
        }
    }
    for issue in &thread.issues {
        let lower = js::to_lower(&issue.display_key);
        let key = lower.strip_prefix('#').unwrap_or(&lower);
        let mut references = vec![issue.url.clone()];
        if issue.display_key.starts_with('#') {
            references.push(format!("{}{}", issue.scope, issue.display_key));
        }
        if names(key, ItemKind::Issue, &references) {
            return true;
        }
    }
    false
}

/// The pick that applies to this query, while it lasts.
fn active_pick<'a>(thread: &'a Subject, normalized: &str, now: f64) -> Option<&'a Pick> {
    let query = picked_query(normalized);
    let prefix = query.encode_utf16().count() >= PICK_PREFIX_MIN_LENGTH;
    let mut exact: Option<&Pick> = None;
    let mut latest: Option<&Pick> = None;
    for pick in thread.opens.iter().flat_map(|opens| &opens.picks) {
        if now - pick.at > PICK_WINDOW_MS {
            continue;
        }
        if pick.query == query && exact.is_none_or(|exact| pick.at > exact.at) {
            exact = Some(pick);
        }
        let matches = pick.query == query || (prefix && pick.query.starts_with(&query));
        if matches && latest.is_none_or(|latest| pick.at > latest.at) {
            latest = Some(pick);
        }
    }
    exact.or(latest)
}

static WORKTREE_BRANCH_PREFIX_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    regex(&format!(
        r"^(?:(?:t3|t3code)/(?={NOT_WS})|t3-(?=[0-9a-f]{{8}}$))"
    ))
});
static FLAT_BRANCH_QUERY_PREFIX_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(^| )t3-(?=[0-9a-f]{1,8}(?: |$))"));
static PULL_REQUEST_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| regex(&format!(r"^(?:pr|pull request|pull){WS}*(?=#?[0-9])")));
static HASH_PREFIX: LazyLock<Regex> = LazyLock::new(|| regex(&format!(r"^#{WS}*")));

fn searchable_branch(branch: Option<&str>) -> Option<String> {
    branch
        .filter(|branch| !branch.is_empty())
        .map(|branch| replace_first(&WORKTREE_BRANCH_PREFIX_PATTERN, branch, ""))
}

fn field(value: &str, weight: f64) -> WeightedField {
    WeightedField {
        value: u16s(value),
        weight,
        ..WeightedField::default()
    }
}

/// `threadSearchFields`.
fn thread_search_fields(thread: &Subject) -> Vec<WeightedField> {
    let mut fields = vec![WeightedField {
        mid_word: true,
        ..field(&thread.title, 1.0)
    }];
    for pull_request in &thread.pull_requests {
        fields.push(field(&format!("#{}", pull_request.number), 1.0));
        if let Some(title) = pull_request
            .title
            .as_deref()
            .filter(|title| !title.is_empty())
        {
            fields.push(field(title, 0.5));
        }
    }
    if let Some(branch) = searchable_branch(thread.branch.as_deref()).filter(|b| !b.is_empty()) {
        fields.push(field(&branch, 0.6));
    }
    if let Some(project) = thread.project_title.as_deref().filter(|p| !p.is_empty()) {
        fields.push(WeightedField {
            context: true,
            ..field(project, 0.25)
        });
    }
    if let Some(label) = thread
        .environment_label
        .as_deref()
        .filter(|label| !label.is_empty())
    {
        fields.push(WeightedField {
            context: true,
            ..field(label, 0.25)
        });
    }
    fields
}

/// `threadFieldQuery`.
fn thread_field_query(normalized: &[u16]) -> U16 {
    let phrase = exact_phrase(normalized);
    let source = js::string(phrase.unwrap_or(normalized));
    let stripped = replace_first(&PULL_REQUEST_PREFIX, &source, "");
    let stripped = replace_first(&HASH_PREFIX, &stripped, "");
    let stripped = replace_first(&WORKTREE_BRANCH_PREFIX_PATTERN, &stripped, "");
    let stripped = FLAT_BRANCH_QUERY_PREFIX_PATTERN
        .replace_all(&stripped, "$1")
        .into_owned();
    if phrase.is_none() || stripped.is_empty() {
        u16s(&stripped)
    } else {
        u16s(&format!("\"{stripped}\""))
    }
}

/// `matchHint`, as whether one exists.
fn match_hint(normalized: &[u16], thread: &Subject, typos: bool) -> bool {
    let mut candidates: Vec<Option<String>> = thread
        .pull_requests
        .iter()
        .map(|pull_request| {
            Some(
                match pull_request.title.as_deref().filter(|t| !t.is_empty()) {
                    Some(title) => format!("#{} {title}", pull_request.number),
                    None => format!("#{}", pull_request.number),
                },
            )
        })
        .collect();
    candidates.push(searchable_branch(thread.branch.as_deref()));
    candidates.push(thread.project_title.clone());
    candidates.push(thread.environment_label.clone());
    let holds = |text: &str, query: &[u16]| {
        match_search_fields(query, &[field(text, 1.0)], typos).map(|found| found.primary_ranges)
    };
    let hint_for = |query: &[u16]| {
        candidates
            .iter()
            .flatten()
            .any(|text| !text.is_empty() && holds(text, query).is_some())
    };
    if hint_for(normalized) {
        return true;
    }
    let (tokens, filler_optional) = query_tokens(normalized);
    let mut project_ranges = Vec::new();
    let mut rest: Vec<U16> = Vec::new();
    let mut words = 0;
    let project = thread.project_title.as_deref().filter(|p| !p.is_empty());
    let label = thread
        .environment_label
        .as_deref()
        .filter(|l| !l.is_empty());
    for token in tokens {
        if filler_optional && is_filler(&token) {
            continue;
        }
        words += 1;
        if let Some(ranges) = project.and_then(|project| holds(project, &token)) {
            project_ranges.extend(ranges);
        } else if label.is_none_or(|label| holds(label, &token).is_none()) {
            rest.push(token);
        }
    }
    if rest.len() == words {
        return false;
    }
    if !rest.is_empty() {
        return hint_for(&rest.join(&[u16::from(b' ')][..]));
    }
    project.is_some() && !project_ranges.is_empty()
}

/// `ThreadSearchMatch`.
#[derive(Clone, Debug)]
pub struct ThreadMatch {
    pub score: f64,
    pub quality: f64,
    pub whole_words: bool,
    pub strong: bool,
    pub picked_at: Option<f64>,
    pub picked_exactly: bool,
    pub group_quality: f64,
    pub linked: bool,
    pub use_: f64,
}

/// `scoreThreadSearch`.
pub fn score_thread_search(
    normalized: &str,
    thread: &Subject,
    now: f64,
    typos: bool,
    picks: bool,
) -> Option<ThreadMatch> {
    let normalized16 = u16s(normalized);
    let fields = thread_search_fields(thread);
    let field_query = thread_field_query(&normalized16);
    let field_match = match_search_fields(&field_query, &fields, typos);
    let linked = linked_item(&normalized16, thread);
    let reference = field_match.is_none()
        && !linked
        && match_reference(exact_phrase(&normalized16).unwrap_or(&normalized16), thread);
    let found = if linked {
        FieldsMatch {
            quality: WHOLE_NAME,
            whole_words: true,
            strong: true,
            primary_ranges: field_match
                .map(|found| found.primary_ranges)
                .unwrap_or_default(),
        }
    } else if let Some(found) = field_match {
        found
    } else if reference {
        FieldsMatch {
            quality: 0.6,
            whole_words: false,
            strong: true,
            primary_ranges: Vec::new(),
        }
    } else {
        return None;
    };
    let title_shows_match = !found.primary_ranges.is_empty();
    let check_hint = !title_shows_match && !reference && !linked && field_query.contains(&0x20);
    if check_hint && !match_hint(&field_query, thread, typos) {
        return None;
    }
    let pick = if picks {
        active_pick(thread, normalized, now)
    } else {
        None
    };
    let use_ = thread_use(thread, now);
    Some(ThreadMatch {
        score: found.quality * js::js_min(USE_BOOST_LIMIT, use_),
        use_,
        quality: found.quality,
        whole_words: found.whole_words,
        group_quality: js::js_min(found.quality, WHOLE_NAME - 0.01),
        strong: found.strong,
        picked_at: pick.map(|pick| pick.at),
        picked_exactly: pick.is_some_and(|pick| pick.query == picked_query(normalized)),
        linked,
    })
}

fn match_class(quality: f64) -> f64 {
    if quality >= WHOLE_NAME {
        3.0
    } else if quality >= 0.7 {
        2.0
    } else if quality >= 0.4 {
        1.0
    } else {
        0.0
    }
}

/// `rankSearchItems`: typos only when no match is strong, then the palette's order.
pub fn rank_search_items<T: Clone>(
    items: &[T],
    score: impl Fn(&T, bool) -> Option<ThreadMatch>,
) -> Vec<(T, ThreadMatch)> {
    let rank = |typos: bool| -> Vec<(T, ThreadMatch)> {
        items
            .iter()
            .filter_map(|item| score(item, typos).map(|found| (item.clone(), found)))
            .collect()
    };
    let mut ranked = rank(false);
    if !ranked.iter().any(|(_, found)| found.strong) {
        ranked = rank(true);
    }
    let word_match = |found: &ThreadMatch| match_class(found.quality).min(2.0);
    let exact_pick_at = |found: &ThreadMatch| {
        if found.picked_exactly {
            found.picked_at.unwrap_or(0.0)
        } else {
            0.0
        }
    };
    let whole_word = |found: &ThreadMatch| f64::from(u8::from(found.whole_words));
    let linked = |found: &ThreadMatch| f64::from(u8::from(found.linked));
    ranked.sort_by(|(_, left), (_, right)| {
        chain([
            linked(right) - linked(left),
            word_match(right) - word_match(left),
            exact_pick_at(right) - exact_pick_at(left),
            match_class(right.quality) - match_class(left.quality),
            right.picked_at.unwrap_or(0.0) - left.picked_at.unwrap_or(0.0),
            whole_word(right) - whole_word(left),
            right.score - left.score,
            right.use_ - left.use_,
        ])
    });
    ranked
}

/// A message hit for `rankMessageMatches`.
pub struct RankedMessage {
    pub source_is_user: bool,
    pub quality: f64,
    pub hits: usize,
    pub message_created_at: Option<String>,
}

/// `rankMessageMatches` (without `withoutTitleMatches`): the indexes of `matches` in rank order.
#[allow(clippy::cast_precision_loss)]
pub fn rank_message_matches(
    matches: &[RankedMessage],
    subject_of: impl Fn(usize) -> Option<Subject>,
    normalized: &str,
    now: f64,
    picks: bool,
) -> Vec<usize> {
    struct Entry {
        index: usize,
        quality: f64,
        tier: f64,
        picked_at: f64,
        score: f64,
    }
    let mut entries: Vec<Entry> = matches
        .iter()
        .enumerate()
        .filter_map(|(index, found)| {
            let subject = subject_of(index)?;
            let quality = found.quality;
            let tier = if is_message_phrase_match(quality) {
                2.0
            } else if quality >= MESSAGE_PREFIX {
                1.0
            } else {
                0.0
            };
            let source_boost = if found.source_is_user { 1.35 } else { 1.0 };
            let picked_at = if picks {
                active_pick(&subject, normalized, now).map_or(0.0, |pick| pick.at)
            } else {
                0.0
            };
            Some(Entry {
                index,
                quality,
                tier,
                picked_at,
                score: (1.0 + (1.0 + found.hits as f64).log2())
                    * thread_usage_boost(&subject, now)
                    * source_boost,
            })
        })
        .collect();
    entries.sort_by(|left, right| {
        chain([
            right.tier - left.tier,
            right.picked_at - left.picked_at,
            right.quality - left.quality,
            right.score - left.score,
            js::locale_compare(
                matches[right.index]
                    .message_created_at
                    .as_deref()
                    .unwrap_or(""),
                matches[left.index]
                    .message_created_at
                    .as_deref()
                    .unwrap_or(""),
            ),
        ])
    });
    entries.into_iter().map(|entry| entry.index).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grade(query: &str, text: &str) -> Option<(f64, usize)> {
        MessageMatcher::new(query)
            .grade(&u16s(text))
            .map(|found| (found.quality, found.offset))
    }

    #[test]
    fn folds_queries_like_the_palette() {
        assert_eq!(fold_search_query("  Café  Tools "), "cafe tools");
        assert_eq!(fold_search_query("\"Fix  Sidebar\""), "\"fix sidebar\"");
        assert_eq!(fold_search_query("’"), "");
    }

    #[test]
    fn grades_message_words() {
        assert_eq!(grade("rust", "I love Rust today"), Some((1.0, 7)));
        assert_eq!(grade("rust", "Trusty"), Some((0.3, 1)));
        assert_eq!(grade("fts", "drafts"), None);
        assert_eq!(grade("mode", "the model works"), Some((0.8, 4)));
        assert_eq!(
            grade("fix sidebar", "please fix the sidebar"),
            Some((1.1, 7))
        );
        assert_eq!(grade("fix sidebar", "fix sidebar now"), Some((1.25, 0)));
        assert_eq!(grade("\"fix sidebar\"", "fix the sidebar"), None);
        assert_eq!(grade("cafe", "un Café noir"), Some((1.0, 3)));
        assert_eq!(
            grade("resume", "my re\u{301}sume\u{301} here"),
            Some((1.0, 3))
        );
        assert_eq!(grade("cafe", "7cafe52bb8"), None);
    }

    #[test]
    fn scores_titles() {
        let subject = Subject {
            title: "Fix the sidebar".into(),
            activity_at: Some(0.0),
            ..Subject::default()
        };
        let found = score_thread_search("sidebar", &subject, 0.0, false, false).unwrap();
        assert_eq!(found.quality, 1.0);
        assert!(found.strong);
        let found = score_thread_search("fix the sidebar", &subject, 0.0, false, false).unwrap();
        assert_eq!(found.quality, 1.5);
        let found = score_thread_search("sidbar", &subject, 0.0, true, false).unwrap();
        assert_eq!(found.quality, TYPO);
        assert!(score_thread_search("zebra", &subject, 0.0, true, false).is_none());
        let found = score_thread_search("debar", &subject, 0.0, false, false).unwrap();
        assert_eq!(found.quality, MID_WORD);
    }
}
