//! The user's dictionary and the filler words (`customWords.ts`, `fillerWords.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::js;

/// A preferred spelling and what else it may be heard as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CustomWord {
    pub term: String,
    pub aliases: Vec<String>,
}

// These scripts are written without spaces, so a neighbour in one of them still ends a word.
const UNSPACED: &str = r"\p{scx=Han}\p{scx=Hiragana}\p{scx=Katakana}";
const MATCH_THRESHOLD: f64 = 0.18;

static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    let letter = format!(r"[[\p{{L}}\p{{M}}\p{{N}}]--[{UNSPACED}]]");
    let space = js::SPACE;
    Regex::new(&format!("{letter}(?:[^{space}{UNSPACED}]*{letter})?")).expect("token pattern")
});
static PLAIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{L}\p{M}\p{N}'’-]+$").expect("plain word"));
static LETTER_OR_DIGIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]").expect("letter"));
static LETTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{L}").expect("letter"));
static JOINING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\t\p{Zs}]+$").expect("joining space"));
static POSSESSIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)['’]s$").expect("possessive"));
static INNER_POSSESSIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?i)['’]s[{}]", js::SPACE)).expect("inner possessive"));

fn match_key(value: &str) -> String {
    LETTER_OR_DIGIT
        .find_iter(value)
        .map(|found| found.as_str())
        .collect::<String>()
        .to_lowercase()
}

fn is_ascii_key(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn soundex(value: &str) -> [u8; 4] {
    let code = |byte: u8| match byte {
        b'B' | b'F' | b'P' | b'V' => b'1',
        b'C' | b'G' | b'J' | b'K' | b'Q' | b'S' | b'X' | b'Z' => b'2',
        b'D' | b'T' => b'3',
        b'L' => b'4',
        b'M' | b'N' => b'5',
        b'R' => b'6',
        _ => b'0',
    };
    let upper = value.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let mut result = [b'0'; 4];
    result[0] = bytes[0];
    let mut previous = code(bytes[0]);
    let mut length = 1;
    for &byte in &bytes[1..] {
        let next = code(byte);
        if next != b'0' && next != previous && length < 4 {
            result[length] = next;
            length += 1;
        }
        previous = next;
    }
    result
}

fn edit_distance(left: &[u8], right: &[u8]) -> usize {
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (row, a) in left.iter().enumerate() {
        let mut current = vec![row + 1];
        for (column, b) in right.iter().enumerate() {
            current.push(
                (current[column] + 1)
                    .min(previous[column + 1] + 1)
                    .min(previous[column] + usize::from(a != b)),
            );
        }
        previous = current;
    }
    previous[right.len()]
}

fn preserve_case(original: &str, replacement: &str) -> String {
    let is_upper = |letter: &str| letter == letter.to_uppercase();
    let mut letters = LETTER.find_iter(original).map(|found| found.as_str());
    let Some(first) = letters.next() else {
        return replacement.to_owned();
    };
    if is_upper(first) && letters.all(is_upper) {
        return replacement.to_uppercase();
    }
    // A term with its own capitals (iOS, macOS) keeps its spelling.
    if is_upper(first) && replacement == replacement.to_lowercase() {
        let mut rest = replacement.chars();
        return rest.next().map_or_else(String::new, |initial| {
            initial.to_uppercase().chain(rest).collect()
        });
    }
    replacement.to_owned()
}

struct WordKey {
    word: String,
    key: String,
}

fn word_keys(words: &[String]) -> Vec<WordKey> {
    let mut keys = Vec::new();
    for word in words {
        let mut sources = vec![word.clone()];
        if word.contains('&') {
            sources.push(word.replace('&', " and "));
        }
        let mut own: Vec<String> = Vec::new();
        for source in sources {
            let key = match_key(&source);
            // A term that loses its symbols to one letter (C# -> c) would claim every standalone
            // letter.
            let unspaced: String = source.chars().filter(|c| !js::is_space(*c)).collect();
            let lost_symbols = key != unspaced.to_lowercase();
            if (js::length(&key) < 2 && lost_symbols) || own.contains(&key) {
                continue;
            }
            own.push(key);
        }
        keys.extend(
            own.into_iter()
                .filter(|key| is_ascii_key(key))
                .map(|key| WordKey {
                    word: word.clone(),
                    key,
                }),
        );
    }
    keys
}

struct Match<'a> {
    word: &'a str,
    score: f64,
    suffix: String,
}

fn best_match<'a>(phrase: &str, keys: &'a [WordKey]) -> Option<Match<'a>> {
    let key = match_key(phrase);
    let suffix = POSSESSIVE.find(phrase).map_or("", |found| found.as_str());
    let stem = if suffix.is_empty() {
        key.as_str()
    } else {
        let mut rest = key.chars();
        rest.next_back();
        rest.as_str()
    };
    if !is_ascii_key(stem) || stem.len() > 50 {
        return None;
    }
    let inner_of = |text: &str| INNER_POSSESSIVE.find_iter(text).count();
    let inner = inner_of(phrase);
    let mut best: Option<Match<'a>> = None;
    for custom in keys {
        if inner > 0 && inner > inner_of(&custom.word) {
            continue;
        }
        let keep_suffix = !suffix.is_empty() && !POSSESSIVE.is_match(&custom.word);
        let candidate = if keep_suffix { stem } else { key.as_str() };
        let (left, right) = (js::length(candidate), custom.key.len());
        if left.min(right) < 4 && candidate != custom.key {
            continue;
        }
        let longest = left.max(right) as f64;
        if left.abs_diff(right) as f64 > (longest * 0.25).max(2.0) {
            continue;
        }
        let distance = if candidate.is_ascii() {
            edit_distance(candidate.as_bytes(), custom.key.as_bytes()) as f64 / longest
        } else {
            // Only a long s ends a key whose stem is ASCII: one letter that cannot match.
            let stem = edit_distance(stem.as_bytes(), custom.key.as_bytes());
            (stem + 1).min(left.max(right)) as f64 / longest
        };
        let letters = |text: &str| text.bytes().all(|byte| byte.is_ascii_alphabetic());
        let phonetic = letters(candidate) && letters(&custom.key);
        let score = if phonetic && soundex(candidate) == soundex(&custom.key) {
            distance * 0.3
        } else {
            distance
        };
        if score < MATCH_THRESHOLD && best.as_ref().is_none_or(|best| score < best.score) {
            best = Some(Match {
                word: &custom.word,
                score,
                suffix: if keep_suffix {
                    suffix.to_owned()
                } else {
                    String::new()
                },
            });
        }
    }
    best
}

/// Fuzzy-matches preferred terms and rewrites aliases to their preferred spelling.
pub(crate) struct Corrector {
    keys: Vec<WordKey>,
    aliases: Option<Aliases>,
}

struct Aliases {
    pattern: fancy_regex::Regex,
    lookup: HashMap<String, String>,
    folded: HashMap<String, String>,
}

fn fold_apostrophes(value: &str) -> String {
    value.replace('’', "'")
}

impl Corrector {
    pub fn new(words: &[String], dictionary: &[CustomWord]) -> Self {
        Self {
            keys: word_keys(words),
            aliases: Aliases::new(dictionary),
        }
    }

    pub fn correct(&self, text: &str) -> String {
        let Some(aliases) = &self.aliases else {
            return self.fuzzy(text);
        };
        let mut output = String::new();
        let mut cursor = 0;
        let mut from = 0;
        // The pattern has no part that can run away on the engine. A blank spelling matches
        // nothing at all, also right behind another match, where an iterator would skip it.
        while let Ok(Some(found)) = aliases.pattern.find_from_pos(text, from) {
            output.push_str(&self.fuzzy(&text[cursor..found.start()]));
            let matched = found.as_str().to_lowercase();
            let term = aliases
                .lookup
                .get(&matched)
                .or_else(|| aliases.folded.get(&fold_apostrophes(&matched)))
                .map_or(found.as_str(), String::as_str);
            output.push_str(term);
            cursor = found.end();
            from = cursor;
            if found.as_str().is_empty() {
                let Some(next) = text[from..].chars().next() else {
                    break;
                };
                from += next.len_utf8();
            }
        }
        output.push_str(&self.fuzzy(&text[cursor..]));
        output
    }

    fn fuzzy(&self, text: &str) -> String {
        if self.keys.is_empty() {
            return text.to_owned();
        }
        // Surrounding punctuation stays in the source; only horizontal space can join words.
        let tokens: Vec<std::ops::Range<usize>> = TOKEN
            .find_iter(text)
            .filter(|word| PLAIN.is_match(word.as_str()))
            .map(|word| word.range())
            .collect();
        let mut output = String::new();
        let mut cursor = 0;
        let mut index = 0;
        while index < tokens.len() {
            let mut best: Option<(usize, Match<'_>)> = None;
            for count in (1..=4.min(tokens.len() - index)).rev() {
                let slice = &tokens[index..index + count];
                if slice
                    .windows(2)
                    .any(|pair| !JOINING.is_match(&text[pair[0].end..pair[1].start]))
                {
                    continue;
                }
                let phrase = &text[slice[0].start..slice[count - 1].end];
                if let Some(found) = best_match(phrase, &self.keys)
                    && best
                        .as_ref()
                        .is_none_or(|(_, best)| found.score <= best.score)
                {
                    best = Some((count, found));
                }
            }
            let Some((count, best)) = best else {
                index += 1;
                continue;
            };
            let (first, last) = (tokens[index].start, tokens[index + count - 1].end);
            output.push_str(&text[cursor..first]);
            output.push_str(&preserve_case(
                &text[first..last - best.suffix.len()],
                best.word,
            ));
            output.push_str(&best.suffix);
            cursor = last;
            index += count;
        }
        output.push_str(&text[cursor..]);
        output
    }
}

impl Aliases {
    fn new(dictionary: &[CustomWord]) -> Option<Self> {
        let mut spellings: Vec<(&str, &str)> = dictionary
            .iter()
            .flat_map(|word| {
                std::iter::once(&word.term)
                    .chain(&word.aliases)
                    .map(|spelling| (spelling.as_str(), word.term.as_str()))
            })
            .collect();
        if spellings.is_empty() {
            return None;
        }
        spellings.sort_by_key(|(spelling, _)| std::cmp::Reverse(js::length(spelling)));
        let mut lookup = HashMap::new();
        let mut folded = HashMap::new();
        let mut branches: Vec<String> = Vec::new();
        for (spelling, term) in spellings {
            lookup.insert(spelling.to_lowercase(), term.to_owned());
            folded
                .entry(fold_apostrophes(spelling).to_lowercase())
                .or_insert_with(|| term.to_owned());
            let branch = fancy_regex::escape(spelling).replace(['\'', '’'], "['’]");
            if !branches.contains(&branch) {
                branches.push(branch);
            }
        }
        let word = format!(r"[[\p{{L}}\p{{M}}\p{{N}}\p{{Pc}}]--[{UNSPACED}]]");
        let pattern = format!("(?i)(?<!{word})(?:{})(?!{word})", branches.join("|"));
        Some(Self {
            pattern: fancy_regex::Regex::new(&pattern).expect("escaped spellings"),
            lookup,
            folded,
        })
    }
}

/// `applySpeechAliases`.
pub(crate) fn apply_aliases(text: &str, words: &[CustomWord]) -> String {
    Corrector::new(&[], words).correct(text)
}

/// `speechRecognitionWords`: hints first, so they survive the 100-term cap that cloud providers
/// such as xAI enforce.
pub(crate) fn recognition_words(hints: &[String], terms: &[String]) -> Vec<String> {
    hints.iter().chain(terms).take(100).cloned().collect()
}

/// `normalizeSpeechCustomWords`.
pub(crate) fn normalize(words: &[CustomWord]) -> Vec<CustomWord> {
    let mut seen = HashSet::new();
    let mut accept = |word: &str| {
        let value = js::single_spaced(word);
        (!value.is_empty() && js::length(&value) <= 50 && seen.insert(value.to_lowercase()))
            .then_some(value)
    };
    let mut normalized = Vec::new();
    for word in words {
        if let Some(term) = accept(&word.term) {
            let mut aliases: Vec<String> = word
                .aliases
                .iter()
                .filter_map(|alias| accept(alias))
                .collect();
            aliases.truncate(8);
            normalized.push(CustomWord { term, aliases });
        }
    }
    normalized.truncate(100);
    normalized
}

const UNIVERSAL_FILLERS: &str = "uh|uhm|umm|uhh|uhhh|ehh|ehm|ahm|hmm|hm|mmm|хм|ммм";
const EDGE: &str = r"[\p{L}\p{N}_]";

fn cue_pattern(cue: &str) -> String {
    let space = format!("[{}]+", js::SPACE);
    js::words(cue)
        .map(|word| fancy_regex::escape(word).into_owned())
        .collect::<Vec<_>>()
        .join(&space)
}

/// `removeSpeechFillerWords`.
pub(crate) fn remove_fillers(text: &str, language: Option<&str>, cue: Option<&str>) -> String {
    let base = language.map(|language| {
        let base = language.split(['-', '_']).next().unwrap_or_default();
        base.to_lowercase()
    });
    let own = match base.as_deref() {
        Some("en") => "|um|ah|eh",
        Some("de") => "|äh|ähm",
        Some("fr") => "|euh",
        _ => "",
    };
    let cue = cue_pattern(cue.unwrap_or_default());
    let fillers = format!("(?:{UNIVERSAL_FILLERS}{own})(?!{EDGE})[,.]?");
    let pattern = if cue.is_empty() {
        format!("(?i)(?<!{EDGE})()?{fillers}")
    } else {
        format!("(?i)(?<!{EDGE})(?:({cue})(?!{EDGE})|{fillers})")
    };
    let pattern = fancy_regex::Regex::new(&pattern).expect("filler pattern");
    let kept = |found: &fancy_regex::Captures<'_>| {
        found
            .get(1)
            .map_or(String::new(), |cue| cue.as_str().to_owned())
    };
    let filtered = pattern.replace_all(text, kept);

    // Runs of horizontal space become one, and none stays beside a line break.
    let mut output = String::with_capacity(filtered.len());
    let mut gap: Option<(usize, char)> = None;
    let is_break = |c: char| c == '\r' || c == '\n';
    for c in filtered.chars() {
        if js::is_space(c) && !is_break(c) {
            gap = Some(gap.map_or((1, c), |(count, first)| (count + 1, first)));
            continue;
        }
        if let Some((count, only)) = gap.take()
            && !is_break(c)
            && !output.ends_with(is_break)
        {
            output.push(if count == 1 { only } else { ' ' });
        }
        output.push(c);
    }
    js::trim(&output).to_owned()
}

/// How often `cue` stands on its own in `text`.
pub(crate) fn count_cue(text: &str, cue: &str) -> usize {
    let cue = cue_pattern(cue);
    if cue.is_empty() {
        return 0;
    }
    let pattern = format!("(?i)(?<!{EDGE}){cue}(?!{EDGE})");
    fancy_regex::Regex::new(&pattern)
        .expect("cue pattern")
        .find_iter(text)
        .count()
}
