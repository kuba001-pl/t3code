//! Permanent vetoes over what the model wants to delete.

use std::collections::HashSet;

use icu_normalizer::ComposingNormalizerBorrowed;

use super::atoms::is_cjk;
use super::itn::{bare, norm, number};
use super::text::{
    contains_any, ends_with_any, has_inner_capital, starts_with_any, trim_end, trim_start,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Keep,
    Filler,
    Opener,
    Restart,
    Correction,
}

fn word_character(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A word as the vocabulary compares it.
fn vocabulary_word(word: &str) -> String {
    let lowered = word.to_lowercase();
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(&lowered)
        .trim_start_matches(|c| !(word_character(c) || matches!(c, '$' | '#')))
        .trim_end_matches(|c| !(word_character(c) || matches!(c, '%' | '#' | '+')))
        .to_owned()
}

/// The dictionary, word by word: a term of several words protects each of them. One letter
/// protects nothing.
pub(crate) struct ProtectedTerms(HashSet<String>);

impl ProtectedTerms {
    pub fn new<T: AsRef<str>>(terms: &[T]) -> Self {
        Self(
            terms
                .iter()
                .flat_map(|term| term.as_ref().split_whitespace())
                .map(vocabulary_word)
                .filter(|word| word.chars().nth(1).is_some())
                .collect(),
        )
    }

    pub fn contains(&self, word: &str) -> bool {
        !self.0.is_empty() && self.0.contains(&vocabulary_word(word))
    }
}

fn has(set: &[&str], word: &str) -> bool {
    set.contains(&word)
}

fn has_number(word: &str) -> bool {
    word.contains(char::is_numeric)
}

fn apostrophe(word: &str) -> String {
    norm(word).replace('’', "'")
}

/// Structured words keep their punctuation. Plain integers may change it.
pub(crate) fn surface_locked(word: &str) -> bool {
    word.contains(is_cjk)
        || contains_any(word, "。、，！？：；")
        || contains_any(word, "@/\\_`-")
        || (has_number(word) && !norm(word).bytes().all(|b| b.is_ascii_digit()))
        || has_inner_capital(word)
        || word
            .split('.')
            .filter(|part| part.contains(char::is_alphanumeric))
            .nth(1)
            .is_some()
}

pub(crate) fn case_locked(word: &str) -> bool {
    surface_locked(word) || has_number(word)
}

fn is_negation(word: &str) -> bool {
    has(
        &[
            "no", "not", "never", "none", "nothing", "nobody", "cannot", "neither", "nor",
            "without",
        ],
        word,
    ) || word.ends_with("n't")
}

fn is_protected(word: &str, terms: &ProtectedTerms) -> bool {
    let bare = apostrophe(word);
    if has(&["uh-huh", "mm-hmm", "mm-hm", "uh-uh"], &bare) {
        return terms.contains(word);
    }
    terms.contains(word) || case_locked(word) || word.contains('-') || is_negation(&bare)
}

fn ends_terminal(word: &str) -> bool {
    ends_with_any(trim_end(word, "\"'”’)]}»"), ".?!。？！")
}

pub(crate) fn starts_uppercase(word: &str) -> bool {
    trim_start(word, "\"'([{“‘«").starts_with(char::is_uppercase)
}

fn ends_word(word: &str) -> bool {
    word.ends_with(char::is_alphanumeric)
}

fn ends_word_or_apostrophe(word: &str) -> bool {
    word.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '\'' | '’'))
}

/// "like" before reported speech, never "was like super flaky".
fn quotative(words: &[&str], i: usize) -> bool {
    if i == 0 || i + 1 == words.len() || norm(words[i]) != "like" {
        return false;
    }
    has(
        &[
            "am", "is", "are", "was", "were", "be", "been", "i'm", "he's", "she's", "it's",
            "we're", "they're", "you're", "say", "says", "said", "go", "goes", "went",
        ],
        &apostrophe(words[i - 1]),
    ) && (starts_with_any(words[i + 1], "\"“‘")
        || has(
            &[
                "i", "we", "you", "he", "she", "they", "it", "let's", "wait", "stop", "hey",
                "wow", "oh", "what", "why", "how",
            ],
            &apostrophe(words[i + 1]),
        ))
}

/// "I mean" as subject and verb right after "what" and the like ("what I mean is").
fn subordinate_i_mean(words: &[&str], actions: &[Action], i: usize) -> bool {
    i > 0
        && i + 1 < words.len()
        && actions[i] == Action::Filler
        && actions[i + 1] == Action::Filler
        && norm(words[i]) == "i"
        && norm(words[i + 1]) == "mean"
        && ends_word(words[i - 1])
        && has(
            &["when", "whenever", "what", "whatever", "if"],
            &norm(words[i - 1]),
        )
}

const SUBJECTS: &[&str] = &["i", "you", "we", "they", "who"];

/// The verb "like" ("I do like the layout"), never the filler.
fn verb_like(words: &[&str], i: usize) -> bool {
    if i == 0
        || i + 1 >= words.len()
        || norm(words[i]) != "like"
        || !ends_word_or_apostrophe(words[i - 1])
    {
        return false;
    }
    let left = apostrophe(words[i - 1]);
    let right = apostrophe(words[i + 1]);
    let gerund = right.len() >= 5
        && right.ends_with("ing")
        && !has(
            &["anything", "everything", "nothing", "something"],
            &right,
        );
    let definite = gerund
        || has(
            &[
                "the", "this", "that", "these", "those", "it", "them", "him", "her", "us", "me",
                "you", "my", "our", "your", "his", "its", "their",
            ],
            &right,
        );
    let noun = definite || right == "a" || right == "an";
    if has(SUBJECTS, &left) {
        return noun && ends_word(words[i]);
    }
    let earlier = (i >= 2 && ends_word_or_apostrophe(words[i - 2]))
        .then(|| apostrophe(words[i - 2]));
    match left.as_str() {
        "don't" | "doesn't" | "didn't" => noun,
        "do" | "does" | "did" => {
            definite
                && earlier.is_some_and(|word| {
                    !has(
                        &[
                            "to", "let's", "lets", "can", "could", "will", "would", "shall",
                            "should", "may", "might", "must",
                        ],
                        &word,
                    )
                })
        }
        "actually" | "really" => noun && earlier.is_some_and(|word| has(SUBJECTS, &word)),
        _ => false,
    }
}

fn la_la(words: &[&str], i: usize) -> bool {
    let la = |i: usize| words.get(i).is_some_and(|word| norm(word) == "la");
    la(i) && (la(i + 1) || i.checked_sub(1).is_some_and(la))
}

/// The same pronoun as object and as subject around a comma ("drop it, it works").
fn clause_boundary_repeat(words: &[&str], start: usize, end: usize) -> bool {
    if end - start != 1 || start == 0 || end + 1 >= words.len() || !words[start].ends_with(',') {
        return false;
    }
    let word = norm(words[start]);
    if !has(&["it", "that", "this"], &word)
        || norm(words[end]) != word
        || !ends_word(words[start - 1])
    {
        return false;
    }
    let previous = norm(words[start - 1]);
    if has(
        &[
            "and", "but", "or", "nor", "so", "yet", "if", "when", "whenever", "while", "because",
            "since", "although", "though", "unless", "until", "whereas", "whether", "where", "i",
            "you", "he", "she", "we", "they", "who", "the", "a", "an", "am", "is", "are", "was",
            "were",
        ],
        &previous,
    ) || (start == 1
        && has(
            &["at", "by", "for", "from", "in", "of", "on", "to", "with"],
            &previous,
        ))
    {
        return false;
    }
    !has(
        &[
            "i", "you", "he", "she", "we", "they", "the", "a", "an", "my", "our", "your", "his",
            "her", "their",
        ],
        &apostrophe(words[end + 1]),
    )
}

fn clause_final_actually(words: &[&str], actions: &[Action], start: usize, end: usize) -> bool {
    let last = words[end - 1];
    end - start >= 2
        && actions[start..end].contains(&Action::Correction)
        && norm(last) == "actually"
        && (end == words.len()
            || ends_terminal(last)
            || ends_with_any(trim_end(last, "\"'”’)]}"), ";:"))
}

/// Whether the word at `end` may replace the protected word at `i`.
fn replacement_allows(
    words: &[&str],
    start: usize,
    end: usize,
    i: usize,
    terms: &ProtectedTerms,
) -> bool {
    let Some(&right) = words.get(end) else {
        return false;
    };
    let word = words[i];
    let negation = apostrophe(word);
    if is_negation(&negation) {
        let next = apostrophe(right);
        let cue = negation == "no"
            && !has(&["what", "why", "how", "where", "who", "when"], &next)
            && words[start..end].iter().any(|word| {
                has(
                    &["wait", "sorry", "mean", "meant", "instead", "rather"],
                    &norm(word),
                )
            });
        if !cue && !is_negation(&next) {
            return false;
        }
    }
    if has_number(word) && !has_number(right) && number(&[right]).is_none() {
        return false;
    }
    if word.contains(is_cjk) && !right.contains(is_cjk) {
        return false;
    }
    let capitals = starts_uppercase(word) && starts_uppercase(right);
    let locked = surface_locked(right);
    let structure_lost =
        (surface_locked(word) || word.contains('-')) && !locked && !right.contains('-');
    let term_lost = terms.contains(word) && !terms.contains(right) && !locked;
    capitals || !(structure_lost || term_lost)
}

/// Structured words repeat only with the same casing: "fooBar, foobar" is not a repeat.
fn same_word(a: &str, b: &str) -> bool {
    let word = norm(a);
    !word.is_empty()
        && if case_locked(a) || case_locked(b) {
            bare(a) == bare(b)
        } else {
            word == norm(b)
        }
}

fn same_words(left: &[&str], right: &[&str]) -> bool {
    left.iter().zip(right).all(|(a, b)| same_word(a, b))
}

/// Whether `words[from..to]` comes again, unchanged and kept, from `end`.
fn repeats(words: &[&str], actions: &[Action], from: usize, to: usize, end: usize) -> bool {
    let count = to - from;
    end + count <= words.len()
        && actions[end..end + count]
            .iter()
            .all(|action| *action == Action::Keep)
        && same_words(&words[from..to], &words[end..end + count])
        && !(count == 1 && has(&["no", "not", "never"], &norm(words[from])))
}

/// Which positions of `start..end` an exact repeat after `end` covers.
fn repeated(words: &[&str], actions: &[Action], start: usize, end: usize) -> Vec<bool> {
    let length = end - start;
    let mut valid = vec![false; length + 1];
    let mut steps: Vec<Option<(usize, bool)>> = vec![None; length];
    valid[length] = true;
    for offset in (0..length).rev() {
        let at = start + offset;
        steps[offset] = if actions[at] == Action::Filler && valid[offset + 1] {
            Some((offset + 1, false))
        } else {
            (offset + 1..=length)
                .rev()
                .find(|next| valid[*next] && repeats(words, actions, at, start + next, end))
                .map(|next| (next, true))
        };
        valid[offset] = steps[offset].is_some();
    }
    let mut mask = vec![false; length];
    let mut at = valid.iter().position(|valid| *valid).unwrap_or(length);
    while let Some(Some((next, repeat))) = steps.get(at) {
        if *repeat {
            mask[at..*next].fill(true);
        }
        at = *next;
    }
    mask
}

/// Brings a proposed deletion back whole when it would lose a protected word without a matching
/// replacement, cross the end of a sentence without an exact repeat, or break the grammar.
/// `paired` marks the states of a spoken correction only. A line of deletions comes back too.
pub(crate) fn enforce(
    words: &[&str],
    actions: &mut [Action],
    paired: &[bool],
    terms: &ProtectedTerms,
) {
    let mut start = 0;
    while start < actions.len() {
        let kind = actions[start];
        if kind == Action::Keep {
            start += 1;
            continue;
        }
        let alone = matches!(kind, Action::Filler | Action::Opener);
        let end = (start..actions.len())
            .find(|&at| {
                if alone {
                    actions[at] != kind
                } else {
                    actions[at] == Action::Keep
                }
            })
            .unwrap_or(actions.len());
        let previous = actions[..start]
            .iter()
            .rposition(|action| *action == Action::Keep);
        if let Some(previous) = previous
            && !ends_terminal(words[previous])
            && let Some(terminal) = (start..end).find(|&at| ends_terminal(words[at]))
            && !actions[start..=terminal]
                .iter()
                .all(|action| *action == Action::Filler)
        {
            let count = terminal + 1 - start;
            let exact = repeats(words, actions, start, terminal + 1, end)
                && ends_terminal(words[end + count - 1]);
            if !exact {
                actions[start..=terminal].fill(Action::Keep);
                start = terminal + 1;
                continue;
            }
        }
        let own_pair = start == 0 || !paired[start - 1] || actions[start - 1] != Action::Keep;
        let covered = repeated(words, actions, start, end);
        let veto = clause_final_actually(words, actions, start, end)
            || clause_boundary_repeat(words, start, end)
            || (start..end).any(|i| {
                quotative(words, i)
                    || verb_like(words, i)
                    || la_la(words, i)
                    || (!covered[i - start]
                        && is_protected(words[i], terms)
                        && !(own_pair
                            && paired[i]
                            && replacement_allows(words, start, end, i, terms)))
            });
        if veto {
            actions[start..end].fill(Action::Keep);
        } else {
            for i in start..end {
                if subordinate_i_mean(words, actions, i) {
                    actions[i..i + 2].fill(Action::Keep);
                }
            }
        }
        start = end;
    }
    if !actions.contains(&Action::Keep) {
        actions.fill(Action::Keep);
    }
}
