//! How well a palette row matches what was typed (`packages/shared/src/paletteSearch.ts`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use icu_normalizer::DecomposingNormalizerBorrowed;
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use super::messages::{self, FindAt};
use crate::i18n::t;

const WHOLE_WORD: f64 = 1.;
const WHOLE_NAME: f64 = 1.5;
const MID_WORD: f64 = 0.3;
const TYPO: f64 = 0.45;
const JOINED_WORDS: f64 = 0.6;
const KEYWORD_QUALITY: f64 = 0.65;
const KEYWORD_QUERY_MIN: usize = 4;
const DAY_MS: f64 = 24. * 60. * 60. * 1000.;
const PICK_PREFIX_MIN: usize = 3;
/// Every keystroke reads each title again, so the folded text is kept.
const FIELD_LIMIT: usize = 100_000;

/// A query may hold these without the item doing so.
const FILLER: [&str; 10] = [
    "a", "an", "and", "for", "in", "of", "on", "the", "to", "with",
];

fn is_accent(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}')
}

/// `normalizeSearchText`: no case or accents, and single spaces.
pub(crate) fn normalize(text: &str) -> String {
    let plain: String = DecomposingNormalizerBorrowed::new_nfkd()
        .normalize_iter(text.chars())
        .filter(|c| !is_accent(*c))
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ς' { 'σ' } else { c })
        .collect();
    let words: Vec<&str> = plain.split_whitespace().collect();
    words.join(" ")
}

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}')
}

fn is_symbol(c: char) -> bool {
    !c.is_ascii()
        && !c.is_alphanumeric()
        && !c.is_whitespace()
        && !matches!(c, '\u{80}'..='\u{bf}' | '\u{2000}'..='\u{206f}' | '\u{3000}'..='\u{303f}' | '\u{fe00}'..='\u{fe0f}')
}

/// The letter without case or accents; one that folds to several stays as it is.
fn fold(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let mut plain = DecomposingNormalizerBorrowed::new_nfkd()
        .normalize_iter(std::iter::once(c))
        .filter(|c| !is_accent(*c))
        .flat_map(char::to_lowercase);
    let folded = match (plain.next(), plain.next()) {
        (Some(only), None) => only,
        _ => c,
    };
    match folded {
        'ς' => 'σ',
        '‘' | '’' => '\'',
        'ł' => 'l',
        'ø' => 'o',
        'đ' | 'ð' => 'd',
        'ħ' => 'h',
        'ı' => 'i',
        other => other,
    }
}

struct Field {
    text: Vec<char>,
    /// Where each letter of `text` is in the source, and the source's end.
    at: Vec<usize>,
    starts: Vec<bool>,
}

impl Field {
    fn new(source: &str) -> Self {
        let letters: Vec<(usize, char)> = source
            .char_indices()
            .filter(|(_, c)| !is_accent(*c))
            .collect();
        let near = |index: Option<usize>| index.and_then(|at| letters.get(at)).map(|(_, c)| *c);
        let starts = (0..letters.len())
            .map(|index| {
                starts_word(
                    near(index.checked_sub(2)),
                    near(index.checked_sub(1)),
                    letters[index].1,
                    near(Some(index + 1)),
                )
            })
            .collect();
        Self {
            text: letters.iter().map(|(_, c)| fold(*c)).collect(),
            at: (letters.iter().map(|(at, _)| *at))
                .chain([source.len()])
                .collect(),
            starts,
        }
    }

    fn kept(source: &str) -> Rc<Self> {
        thread_local! {
            static FIELDS: RefCell<HashMap<String, Rc<Field>>> = RefCell::default();
        }
        FIELDS.with_borrow_mut(|fields| {
            if let Some(field) = fields.get(source) {
                return field.clone();
            }
            if fields.len() >= FIELD_LIMIT {
                fields.clear();
            }
            let field = Rc::new(Self::new(source));
            fields.insert(source.to_owned(), field.clone());
            field
        })
    }

    fn holds(&self, word: &[char], at: usize) -> bool {
        self.text[at..].starts_with(word)
    }

    fn ends_word(&self, end: usize) -> bool {
        end >= self.text.len() || self.starts[end] || !self.text[end].is_alphanumeric()
    }

    fn word_end(&self, at: usize) -> usize {
        let mut end = at + 1;
        while !self.ends_word(end) {
            end += 1;
        }
        end
    }

    fn source(&self, range: &Range<usize>) -> Range<usize> {
        self.at[range.start]..self.at[range.end]
    }
}

/// `findMatchIndices`: where the letters of `query` are in `value`, in order; none unless all
/// are there.
pub(super) fn letters(value: &str, query: &str) -> Vec<Range<usize>> {
    let (value, query) = (Field::new(value), Field::new(query));
    let mut wanted = query.text.iter().peekable();
    let mut found: Vec<Range<usize>> = Vec::new();
    for (index, c) in value.text.iter().enumerate() {
        if wanted.next_if_eq(&c).is_some() {
            let range = value.source(&(index..index + 1));
            match found.last_mut() {
                Some(last) if last.end == range.start => last.end = range.end,
                _ => found.push(range),
            }
        }
    }
    if wanted.peek().is_some() {
        found.clear();
    }
    found
}

/// After a non-letter, at a camelCase or digit boundary, or at any Chinese or Japanese letter.
fn starts_word(before: Option<char>, previous: Option<char>, c: char, next: Option<char>) -> bool {
    if !c.is_alphanumeric() && !is_symbol(c) {
        return false;
    }
    let Some(previous) = previous else {
        return true;
    };
    if matches!(previous, '\'' | '’') && before.is_some_and(char::is_alphanumeric) {
        return false;
    }
    !previous.is_alphanumeric()
        || (previous.is_lowercase() && c.is_uppercase())
        || (previous.is_uppercase() && c.is_uppercase() && next.is_some_and(char::is_lowercase))
        || previous.is_numeric() != c.is_numeric()
        || is_cjk(c)
}

/// What was typed, folded and split into words.
pub(super) struct Query {
    text: String,
    tokens: Vec<Vec<char>>,
    /// In double quotes: its words together, as typed.
    exact: bool,
    filler_optional: bool,
    /// Threads picked for the same words before come first.
    picks: bool,
}

fn is_filler(token: &[char]) -> bool {
    FILLER
        .iter()
        .any(|word| word.chars().eq(token.iter().copied()))
}

impl Query {
    /// `foldSearchQuery`; `None` when there is nothing to look for.
    pub(super) fn new(typed: &str) -> Option<Self> {
        let trimmed = typed.trim();
        let quote = |c: Option<char>| matches!(c, Some('"' | '“' | '”'));
        let exact = trimmed.chars().count() > 2
            && quote(trimmed.chars().next())
            && quote(trimmed.chars().last());
        let bare = trimmed.trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’')
        });
        Self::folded(bare, exact)
    }

    fn folded(words: &str, exact: bool) -> Option<Self> {
        let tokens: Vec<Vec<char>> = words
            .split_whitespace()
            .map(|word| word.chars().filter(|c| !is_accent(*c)).map(fold).collect())
            .filter(|word: &Vec<char>| !word.is_empty())
            .collect();
        let text: Vec<String> = tokens.iter().map(|word| word.iter().collect()).collect();
        (!tokens.is_empty()).then(|| Self {
            text: text.join(" "),
            filler_optional: tokens.iter().any(|token| !is_filler(token)),
            tokens,
            exact,
            picks: true,
        })
    }

    /// For a list filter, where a pick would move rows unexplained.
    pub fn without_picks(mut self) -> Self {
        self.picks = false;
        self
    }

    /// `pickedQuery`: as the server keeps it with the thread picked for it.
    pub(super) fn picked(&self) -> String {
        let kept: String = self.text.chars().take(32).collect();
        kept.trim_end().to_owned()
    }

    /// Whether `name` begins with everything typed.
    pub(super) fn starts(&self, name: &str) -> bool {
        Self::folded(name, false).is_some_and(|name| name.text.starts_with(&self.text))
    }

    /// `threadFieldQuery`: without the prefixes the stored fields leave out.
    fn for_thread(&self) -> Option<Self> {
        let mut text = self.text.as_str();
        for prefix in [t("pull request"), "pull", "pr"] {
            if let Some(rest) = text.strip_prefix(prefix).map(str::trim_start)
                && rest
                    .trim_start_matches('#')
                    .starts_with(|c: char| c.is_ascii_digit())
            {
                text = rest;
                break;
            }
        }
        let text = text.strip_prefix('#').map_or(text, str::trim_start);
        let words: Vec<&str> = searchable_branch(text)
            .split(' ')
            .map(|word| {
                word.strip_prefix("t3-")
                    .filter(|rest| {
                        (1..=8).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                    .unwrap_or(word)
            })
            .collect();
        Self::folded(&words.join(" "), self.exact)
    }
}

/// `WORKTREE_BRANCH_PREFIX_PATTERN`: most branches start with it, so it says nothing.
fn searchable_branch(branch: &str) -> &str {
    let nested = ["t3/", "t3code/"]
        .iter()
        .find_map(|prefix| branch.strip_prefix(prefix))
        .filter(|rest| !rest.is_empty() && !rest.starts_with(' '));
    let flat = || {
        branch
            .strip_prefix("t3-")
            .filter(|rest| rest.len() == 8 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    nested.or_else(flat).unwrap_or(branch)
}

struct Hit {
    score: f64,
    ranges: Vec<Range<usize>>,
}

impl Hit {
    fn at(score: f64, range: Range<usize>) -> Self {
        Self {
            score,
            ranges: vec![range],
        }
    }
}

/// `matchToken`: a word's start, a joined pair of words, inside a word, or a typo.
fn find_token(field: &Field, token: &[char], typos: bool, name: bool, inside: bool) -> Option<Hit> {
    let own_boundary = !token[0].is_alphanumeric() && !is_symbol(token[0]);
    let mut best: Option<Hit> = None;
    for at in 0..=field.text.len().checked_sub(token.len())? {
        if !field.holds(token, at) {
            continue;
        }
        let end = at + token.len();
        if field.starts[at] || own_boundary {
            if field.ends_word(end) {
                return Some(Hit::at(WHOLE_WORD, at..end));
            }
            let rest = field.text[end..]
                .iter()
                .take_while(|c| c.is_alphanumeric())
                .count();
            let score = 0.7 + 0.2 * token.len() as f64 / (token.len() + rest) as f64;
            if best.as_ref().is_none_or(|best| score > best.score) {
                best = Some(Hit::at(score, at..end));
            }
        } else if inside && token.len() >= 4 && best.is_none() {
            best = Some(Hit::at(MID_WORD, at..end));
        }
    }
    if best.as_ref().is_some_and(|best| best.score > MID_WORD) {
        return best;
    }
    if name && let Some(joined) = find_joined(field, token) {
        return Some(joined);
    }
    // Numbers never match with a typo: pull requests have to stay apart.
    if typos && token.len() >= 3 && token.iter().any(|c| c.is_alphabetic()) {
        return find_typo(field, token).or(best);
    }
    best
}

/// `matchJoinedWords`: "vscode" for "VS Code", without "inth" for "in thread".
fn find_joined(field: &Field, token: &[char]) -> Option<Hit> {
    let first = field.starts.iter().position(|start| *start)?;
    (first..field.text.len())
        .filter(|at| field.starts[*at] && field.text[*at] == token[0])
        .find_map(|start| {
            let mut runs: Vec<Range<usize>> = Vec::new();
            let (mut at, mut rest) = (start, token);
            while !rest.is_empty() && at < field.text.len() {
                let end = field.word_end(at);
                let word = &field.text[at..end];
                if word.starts_with(rest) {
                    runs.push(at..at + rest.len());
                    rest = &[];
                } else {
                    let after = rest.strip_prefix(word)?;
                    runs.push(at..end);
                    rest = after;
                    at = end;
                    let after_apostrophe = field.text.get(at) == Some(&'\'')
                        && at + 1 < field.text.len()
                        && field.text[at + 1..field.word_end(at + 1)].starts_with(rest);
                    if after_apostrophe {
                        at += 1;
                    } else {
                        while at < field.text.len() && !field.starts[at] {
                            at += 1;
                        }
                    }
                }
            }
            let (last, before) = runs.split_last()?;
            let clear = last.end == field.word_end(last.start)
                || last.len() >= 3
                || start == first
                || before.iter().all(|run| run.len() >= 3);
            (rest.is_empty() && !before.is_empty() && clear).then_some(Hit {
                score: JOINED_WORDS,
                ranges: runs,
            })
        })
}

fn find_typo(field: &Field, token: &[char]) -> Option<Hit> {
    // Short words forgive a swapped pair or one missing letter only.
    let short = token.len() <= 4;
    (0..field.text.len())
        .filter(|at| field.starts[*at])
        .find_map(|start| {
            let word = &field.text[start..];
            let swapped = token.len() > 3 && word[0] == token[1] && word.get(1) == Some(&token[0]);
            if word[0] != token[0] && !swapped {
                return None;
            }
            let length = 1 + word[1..].iter().take_while(|c| c.is_alphanumeric()).count();
            [
                Some(token.len()),
                (!short).then(|| token.len() - 1),
                Some(token.len() + 1),
            ]
            .into_iter()
            .flatten()
            .filter(|size| *size <= length)
            .find(|size| within_one_edit(token, &word[..*size], short && *size == token.len()))
            .map(|size| Hit::at(TYPO, start..start + size))
        })
}

fn within_one_edit(left: &[char], right: &[char], swap_only: bool) -> bool {
    let same = left.iter().zip(right).take_while(|(a, b)| a == b).count();
    let (left, right) = (&left[same..], &right[same..]);
    let swapped = left.len() > 1
        && right.len() > 1
        && left[0] == right[1]
        && left[1] == right[0]
        && left[2..] == right[2..];
    let after = |rest: &[char]| rest.get(1..).unwrap_or_default().to_vec();
    swapped
        || (!swap_only
            && (left == right
                || after(left) == after(right)
                || after(left) == right
                || left == after(right)))
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    /// Hidden words: only a word's start counts, without typos.
    Keyword,
    /// The same for a short query: only whole words.
    WholeKeyword,
    /// Where a thread is; it helps a match but does not make it a strong one.
    Context,
    /// A thread's title, where a token may be inside a word.
    Title,
}

struct Weighted<'a> {
    value: &'a str,
    weight: f64,
    kind: Kind,
}

struct FieldsMatch {
    quality: f64,
    whole_words: bool,
    strong: bool,
    /// Byte ranges in the first field.
    ranges: Vec<Range<usize>>,
}

/// `matchSearchFields`: every word has to be in some field.
fn match_fields(query: &Query, fields: &[Weighted], typos: bool) -> Option<FieldsMatch> {
    if query.exact {
        return match_exact(query, fields);
    }
    let prepared: Vec<Rc<Field>> = fields
        .iter()
        .map(|field| Field::kept(field.value))
        .collect();
    let (mut total, mut counted, mut whole, mut strong) = (0., 0, true, true);
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for token in &query.tokens {
        let (mut best, mut at_start) = (0., false);
        for (index, (weighted, field)) in fields.iter().zip(&prepared).enumerate() {
            if index > 0 && at_start && best >= weighted.weight {
                continue;
            }
            let keyword = matches!(weighted.kind, Kind::Keyword | Kind::WholeKeyword);
            let inside = weighted.kind == Kind::Title;
            let Some(hit) = find_token(field, token, typos && !keyword, index == 0, inside) else {
                continue;
            };
            let least = match weighted.kind {
                Kind::WholeKeyword => WHOLE_WORD,
                Kind::Keyword => 0.7,
                _ => 0.,
            };
            if hit.score < least {
                continue;
            }
            if index == 0 {
                ranges.extend(hit.ranges.iter().map(|range| field.source(range)));
            }
            at_start |= hit.score >= 0.7 && weighted.kind != Kind::Context;
            best = f64::max(best, hit.score * weighted.weight);
        }
        let filler = is_filler(token);
        if best == 0. {
            if query.filler_optional && filler {
                continue;
            }
            return None;
        }
        strong &= at_start;
        total += best;
        counted += 1;
        whole &= if filler {
            query.filler_optional
        } else {
            token.len() >= PICK_PREFIX_MIN && best >= WHOLE_WORD
        };
    }
    let mut quality = total / f64::from(counted.max(1));
    if let Some(name) = prepared.first() {
        let typed: Vec<char> = query.text.chars().collect();
        if name.text == typed {
            quality += WHOLE_NAME - WHOLE_WORD;
        } else if query.tokens.len() > 1 && name.text.windows(typed.len()).any(|at| at == typed) {
            quality += 0.25;
        }
    }
    Some(FieldsMatch {
        quality,
        whole_words: whole,
        strong,
        ranges: merged(ranges),
    })
}

fn merged(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| range.start);
    let mut joined: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match joined.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => joined.push(range),
        }
    }
    joined
}

/// `matchExactPhrase`: one field holds the words together, each of them whole.
fn match_exact(query: &Query, fields: &[Weighted]) -> Option<FieldsMatch> {
    let find = |field: &Field| {
        let own_boundary = !query.tokens[0][0].is_alphanumeric() && !is_symbol(query.tokens[0][0]);
        (0..field.text.len()).find_map(|start| {
            if !field.starts[start] && !own_boundary {
                return None;
            }
            let mut end = start;
            for (index, word) in query.tokens.iter().enumerate() {
                let spaces = field.text[end..]
                    .iter()
                    .take_while(|c| c.is_whitespace())
                    .count();
                if index > 0 && spaces == 0 {
                    return None;
                }
                end += spaces;
                if !field.holds(word, end) {
                    return None;
                }
                end += word.len();
            }
            field.ends_word(end).then_some(start..end)
        })
    };
    let mut best = 0.;
    let mut ranges = Vec::new();
    let mut bonus = 0.;
    for (index, weighted) in fields.iter().enumerate() {
        let field = Field::kept(weighted.value);
        let Some(range) = find(&field) else {
            continue;
        };
        best = f64::max(best, weighted.weight);
        if index == 0 {
            bonus = if range == (0..field.text.len()) {
                WHOLE_NAME - WHOLE_WORD
            } else if query.tokens.len() > 1 {
                0.25
            } else {
                0.
            };
            ranges.push(field.source(&range));
        }
    }
    (best > 0.).then_some(FieldsMatch {
        quality: best + bonus,
        whole_words: best >= WHOLE_WORD,
        strong: true,
        ranges,
    })
}

/// Why a thread is listed when its title does not show it.
#[derive(Clone)]
pub struct Hint {
    pub label: &'static str,
    /// The text is a message, the user's own or an agent's.
    pub message: Option<bool>,
    pub text: String,
    pub ranges: Vec<Range<usize>>,
}

#[derive(Clone, Default)]
pub(super) struct Match {
    score: f64,
    quality: f64,
    /// What its group ranks by.
    group: f64,
    strong: bool,
    whole_words: bool,
    linked: bool,
    picked_at: f64,
    picked_exactly: bool,
    usage: f64,
    pub hint: Option<Hint>,
}

/// `scoreSearchTerms`: the name first, then hidden keywords, which count less.
pub(super) fn score_terms(query: &Query, terms: &[String], typos: bool) -> Option<Match> {
    let letters = |counted: &dyn Fn(&[char]) -> bool| {
        let words = query.tokens.iter().filter(|token| counted(token));
        words.map(|token| token.len() + 1).sum::<usize>()
    };
    let meaningful = match letters(&|token| !is_filler(token)) {
        0 => letters(&|_| true),
        some => some,
    };
    let short = meaningful <= KEYWORD_QUERY_MIN;
    let fields: Vec<Weighted> = terms
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let (weight, kind) = match (index, short) {
                (0, _) => (1., Kind::Plain),
                (_, true) => (0.8, Kind::WholeKeyword),
                (_, false) => (0.6, Kind::Keyword),
            };
            Weighted {
                value,
                weight,
                kind,
            }
        })
        .collect();
    let found = match_fields(query, &fields, typos)?;
    Some(Match {
        score: found.quality,
        quality: found.quality,
        group: if found.ranges.is_empty() {
            found.quality.min(KEYWORD_QUALITY)
        } else {
            found.quality
        },
        strong: found.strong,
        whole_words: found.quality >= WHOLE_WORD,
        ..Match::default()
    })
}

struct Linked {
    issue: bool,
    /// Its number or key, without "#".
    key: String,
    name: String,
    title: Option<String>,
    references: Vec<String>,
}

/// `threadSearchPullRequests` and the linked issues.
fn linked(thread: &ThreadShell) -> Vec<Linked> {
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
    let pull_request = |link: &serde_json::Value, title: Option<String>| {
        let number = link["number"].as_u64()?;
        Some(Linked {
            issue: false,
            key: number.to_string(),
            name: format!("#{number}"),
            title,
            references: vec![
                format!(
                    "{}#{number}",
                    link["repository"].as_str().unwrap_or_default()
                ),
                text(&link["url"]).unwrap_or_default(),
            ],
        })
    };
    let mut links: Vec<_> = crate::pr_detail::links(thread).collect();
    links.sort_by_key(|link| std::cmp::Reverse(link["snapshot"]["updatedAt"].as_str()));
    let mut all: Vec<Linked> = links
        .iter()
        .enumerate()
        .filter_map(|(index, link)| {
            // Only the newest few match by title.
            let title = (index < 3)
                .then(|| text(&link["snapshot"]["title"]))
                .flatten();
            pull_request(link, title)
        })
        .collect();
    let single = ["branchPullRequest", "linkedPullRequest"];
    for link in single.iter().filter_map(|name| thread.extra.get(*name)) {
        if let Some(entry) = pull_request(link, None)
            && !all
                .iter()
                .any(|known| known.references[0].eq_ignore_ascii_case(&entry.references[0]))
        {
            all.push(entry);
        }
    }
    let issues = thread
        .extra
        .get("issues")
        .and_then(|issues| issues.as_array());
    all.extend(issues.into_iter().flatten().filter_map(|issue| {
        let name = text(&issue["displayKey"])?;
        let mut references = vec![text(&issue["url"]).unwrap_or_default()];
        if name.starts_with('#') {
            references.push(format!(
                "{}{name}",
                issue["scope"].as_str().unwrap_or_default()
            ));
        }
        Some(Linked {
            issue: true,
            key: name.trim_start_matches('#').to_lowercase(),
            title: text(&issue["title"]),
            references,
            name,
        })
    }));
    all
}

/// `pullRequestMatchesSearchQuery`: every word is in the thread's pull requests.
pub(super) fn names_pull_request(query: &Query, thread: &ThreadShell) -> bool {
    let mut terms = String::new();
    for link in linked(thread).into_iter().filter(|link| !link.issue) {
        for term in [link.name]
            .into_iter()
            .chain(link.references)
            .chain(link.title)
        {
            terms.push_str(&term.to_lowercase());
            terms.push(' ');
        }
    }
    let mut words = query.text.split(' ');
    !terms.is_empty() && words.all(|word| terms.contains(word))
}

/// The link without its scheme and anything past the pull request or issue.
fn canonical_link(link: &str) -> String {
    let link = link.to_lowercase();
    let bare = link
        .split_once("://")
        .map_or(link.as_str(), |(_, rest)| rest);
    let bare = bare.split(['?', '#']).next().unwrap_or_default();
    let parts: Vec<&str> = bare.trim_end_matches('/').split('/').collect();
    let route = parts.iter().rposition(|part| {
        matches!(
            *part,
            "pull" | "pulls" | "pull-requests" | "issue" | "issues" | "merge_requests"
        )
    });
    match route.filter(|at| parts.len() > at + 1) {
        Some(at) => parts[..at + 2].join("/"),
        None => parts.join("/"),
    }
}

/// `linkedItemHint`: the pull request or issue the whole query names.
fn names_linked(query: &str, links: &[Linked]) -> Option<Hint> {
    let bare = [t("pull request"), "pull", "pr", "issue"]
        .iter()
        .find_map(|kind| Some((*kind, query.strip_prefix(kind)?.trim_start())));
    let digits = |text: &str| {
        let number = text.strip_prefix('#').map_or(text, str::trim_start);
        (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
            .then(|| number.to_owned())
    };
    let is_key = || {
        query.split_once('-').is_some_and(|(team, number)| {
            team.starts_with(|c: char| c.is_ascii_lowercase()) && digits(number).is_some()
        })
    };
    let by_key = match bare.and_then(|(kind, rest)| Some((kind, digits(rest)?))) {
        Some((kind, number)) => Some((Some(kind == "issue"), number)),
        None => digits(query)
            .map(|number| (None, number))
            .or_else(|| is_key().then(|| (Some(true), query.to_owned()))),
    };
    let item = if let Some((issue, key)) = by_key {
        links
            .iter()
            .find(|link| link.key == key && issue.is_none_or(|issue| issue == link.issue))
    } else if query.contains('/') && !query.contains(' ') {
        links.iter().find(|link| {
            link.references.iter().any(|reference| {
                reference.eq_ignore_ascii_case(query)
                    || (query.contains('.') && canonical_link(reference) == canonical_link(query))
            })
        })
    } else {
        None
    }?;
    Some(Hint {
        message: None,
        label: if item.issue { t("Issue") } else { t("PR") },
        text: match &item.title {
            Some(title) => format!("{} {title}", item.name),
            None => item.name.clone(),
        },
        ranges: std::iter::once(0..item.name.len()).collect(),
    })
}

/// `matchReference`: a long part of the thread's id or of a link.
fn names_reference(query: &str, thread: &ThreadShell, links: &[Linked]) -> bool {
    let anywhere = query.contains(|c: char| c.is_ascii_digit());
    let not_cut = |text: &str, end: usize| !text[end..].starts_with(|c: char| c.is_ascii_digit());
    let matches = |reference: &str| {
        let folded = reference.to_lowercase();
        if folded.is_empty() {
            return false;
        }
        if !anywhere {
            return folded.starts_with(query);
        }
        folded
            .find(query)
            .is_some_and(|at| not_cut(&folded, at + query.len()))
            || (query.starts_with(&folded) && not_cut(query, folded.len()))
    };
    query.len() >= 8
        && (matches(thread.id.as_str())
            || (links.iter().filter(|link| !link.issue))
                .any(|link| link.references.iter().any(|reference| matches(reference))))
}

/// `matchHint`: the field that explains a match the title does not show.
fn explain(query: &Query, fields: &[(&'static str, String)], typos: bool) -> Option<Hint> {
    let holds = |text: &str, query: &Query| {
        let field = Weighted {
            value: text,
            weight: 1.,
            kind: Kind::Plain,
        };
        match_fields(query, &[field], typos).map(|found| found.ranges)
    };
    let hint_for = |query: &Query| {
        fields.iter().find_map(|(label, text)| {
            Some(Hint {
                message: None,
                label,
                ranges: holds(text, query)?,
                text: text.clone(),
            })
        })
    };
    if let Some(hint) = hint_for(query) {
        return Some(hint);
    }
    let named = |label: &str| fields.iter().find(|(name, _)| *name == label);
    let (project, environment) = (named(t("Project")), named(t("Environment")));
    let (mut ranges, mut rest, mut words) = (Vec::new(), Vec::new(), 0);
    for token in &query.tokens {
        if query.filler_optional && is_filler(token) {
            continue;
        }
        words += 1;
        let word: String = token.iter().collect();
        let Some(alone) = Query::folded(&word, false) else {
            continue;
        };
        if let Some(found) = project.and_then(|(_, text)| holds(text, &alone)) {
            ranges.extend(found);
        } else if environment.is_none_or(|(_, text)| holds(text, &alone).is_none()) {
            rest.push(word);
        }
    }
    if rest.len() == words {
        return None;
    }
    if !rest.is_empty() {
        return hint_for(&Query::folded(&rest.join(" "), false)?);
    }
    let (label, text) = project.filter(|_| !ranges.is_empty())?;
    Some(Hint {
        message: None,
        label,
        text: text.clone(),
        ranges: merged(ranges),
    })
}

fn decay(age_ms: f64) -> f64 {
    2f64.powf(-age_ms.max(0.) / (14. * DAY_MS))
}

/// `threadUse`: recent and often opened threads come first among equal matches.
fn usage(thread: &ThreadShell, now: f64) -> f64 {
    let field = |name: &str| thread.extra.get(name).and_then(|value| value.as_str());
    let opens = thread.extra.get("opens").filter(|opens| !opens.is_null());
    if opens.is_none()
        && field("latestUserMessageAt").is_some()
        && field("latestUserAuthoredMessageAt").is_none()
    {
        return 0.65;
    }
    let activity = field("latestUserMessageAt").unwrap_or(&thread.updated_at);
    let recency = crate::time::parse_iso_ms(activity).map_or(0., |at| decay(now - at as f64));
    let opened = opens.map_or(0., |opens| {
        let at = opens["scoredAt"].as_f64().or(opens["openedAt"].as_f64());
        opens["score"].as_f64().unwrap_or(0.) * decay(now - at.unwrap_or(0.))
    });
    let pinned = if crate::thread_list::is_pinned(thread) {
        0.15
    } else {
        0.
    };
    let settled = if crate::thread_list::is_settled(thread) {
        0.15
    } else {
        0.
    };
    1. + recency + 0.5 * (1. + opened).log2() + pinned - settled
}

/// `activePick`: when the thread was last picked for this query, and whether for exactly it.
fn picked(thread: &ThreadShell, query: &Query, now: f64) -> Option<(f64, bool)> {
    if !query.picks {
        return None;
    }
    let typed = query.picked();
    let picks = thread.extra.get("opens")?["picks"].as_array()?;
    picks
        .iter()
        .filter_map(|pick| Some((pick["query"].as_str()?, pick["at"].as_f64()?)))
        .filter(|(_, at)| now - at <= 21. * DAY_MS)
        .filter(|(text, _)| {
            *text == typed || (typed.chars().count() >= PICK_PREFIX_MIN && text.starts_with(&typed))
        })
        .map(|(text, at)| (at, text == typed))
        .max_by(|a, b| a.1.cmp(&b.1).then(a.0.total_cmp(&b.0)))
}

/// `scoreThreadSearch`.
pub(super) fn score_thread(
    query: &Query,
    thread: &ThreadShell,
    project: Option<&str>,
    environment: Option<&str>,
    now: i64,
    typos: bool,
) -> Option<Match> {
    let links = linked(thread);
    let words = query.for_thread();
    let words = words.as_ref().unwrap_or(query);
    let branch = thread.branch.as_deref().map(searchable_branch);
    let plain = |value, weight| Weighted {
        value,
        weight,
        kind: Kind::Plain,
    };
    let mut fields = vec![Weighted {
        value: &thread.title,
        weight: 1.,
        kind: Kind::Title,
    }];
    for link in links.iter().filter(|link| !link.issue) {
        fields.push(plain(&link.name, 1.));
        fields.extend(link.title.as_deref().map(|title| plain(title, 0.5)));
    }
    fields.extend(branch.map(|branch| plain(branch, 0.6)));
    fields.extend(
        [project, environment]
            .into_iter()
            .flatten()
            .map(|value| Weighted {
                value,
                weight: 0.25,
                kind: Kind::Context,
            }),
    );
    let found = match_fields(words, &fields, typos);
    let named = names_linked(&query.text, &links);
    let reference =
        found.is_none() && named.is_none() && names_reference(&query.text, thread, &links);
    let title_shows = found.as_ref().is_some_and(|found| !found.ranges.is_empty());
    let (quality, whole_words, strong) = match (&named, &found) {
        (Some(_), _) => (WHOLE_NAME, true, true),
        (None, Some(found)) => (found.quality, found.whole_words, found.strong),
        (None, None) if reference => (0.6, false, true),
        (None, None) => return None,
    };
    let is_linked = named.is_some();
    let hint = if title_shows {
        None
    } else if is_linked {
        named
    } else if reference {
        Some(Hint {
            message: None,
            label: t("ID or link"),
            text: query.text.clone(),
            ranges: Vec::new(),
        })
    } else {
        let mut places: Vec<(&'static str, String)> = links
            .iter()
            .filter(|link| !link.issue)
            .map(|link| match &link.title {
                Some(title) => (t("PR"), format!("{} {title}", link.name)),
                None => (t("PR"), link.name.clone()),
            })
            .collect();
        let named = [
            (t("Branch"), branch),
            (t("Project"), project),
            (t("Environment"), environment),
        ];
        places.extend(
            named
                .into_iter()
                .filter_map(|(label, text)| Some((label, text?.to_owned()))),
        );
        let hint = explain(words, &places, typos);
        // Words spread over unrelated fields are a coincidence.
        if hint.is_none() && words.tokens.len() > 1 {
            return None;
        }
        hint
    };
    let now = now as f64;
    let usage = usage(thread, now);
    let pick = picked(thread, query, now);
    Some(Match {
        score: quality * usage.min(2.5),
        quality,
        // Every new thread is called "New thread" for a while: no whole name.
        group: quality.min(WHOLE_NAME - 0.01),
        strong,
        whole_words,
        linked: is_linked,
        picked_at: pick.map_or(0., |(at, _)| at),
        picked_exactly: pick.is_some_and(|(_, exactly)| exactly),
        usage,
        hint,
    })
}

/// Whole words and prefixes share a class, so such groups keep their order.
fn class(quality: f64) -> u8 {
    match quality {
        q if q >= WHOLE_NAME => 3,
        q if q >= 0.7 => 2,
        q if q >= 0.4 => 1,
        _ => 0,
    }
}

impl Match {
    /// `isWholeNameMatch`.
    pub(super) fn is_whole_name(&self) -> bool {
        self.quality >= WHOLE_NAME
    }
}

/// The words of a query that messages are looked through for: longer ones, or two letters of
/// Chinese or Japanese (`messageSearchTokens`).
fn message_words(query: &Query) -> impl Iterator<Item = &Vec<char>> {
    let long = |word: &&Vec<char>| {
        word.len() >= 3 || (word.len() == 2 && word.iter().copied().any(is_cjk))
    };
    query.tokens.iter().filter(long)
}

pub(super) fn searches_messages(typed: &str) -> bool {
    Query::new(typed).is_some_and(|query| message_words(&query).next().is_some())
}

/// `isMessagePhraseMatch`: the words are written together as typed.
pub(super) fn is_phrase(quality: f64) -> bool {
    quality >= 1.25
}

/// `rankMessageMatches`, without the threads whose title says it better.
pub(super) fn rank_messages<'a>(
    query: &Query,
    hits: impl Iterator<
        Item = (
            &'a messages::Hit,
            &'a ThreadShell,
            Option<&'a str>,
            Option<String>,
        ),
    >,
    now: i64,
) -> Vec<ThreadId> {
    let mut ranked: Vec<_> = hits
        .filter_map(|(hit, thread, project, place)| {
            let tier = if is_phrase(hit.quality) {
                2
            } else {
                u8::from(hit.quality >= 0.8)
            };
            let title = score_thread(query, thread, project, place.as_deref(), now, false);
            if title.is_some_and(|title| tier < 2 || title.is_whole_name()) {
                return None;
            }
            let now = now as f64;
            let picked = picked(thread, query, now).map_or(0., |(at, _)| at);
            let own = if hit.user { 1.35 } else { 1. };
            let score = (1. + (1. + hit.hits).log2()) * usage(thread, now).min(2.5) * own;
            Some((tier, picked, score, hit))
        })
        .collect();
    ranked.sort_by(
        |(a_tier, a_picked, a_score, a), (b_tier, b_picked, b_score, b)| {
            (b_tier.cmp(a_tier))
                .then(b_picked.total_cmp(a_picked))
                .then(b.quality.total_cmp(&a.quality))
                .then(b_score.total_cmp(a_score))
                .then(b.at.cmp(&a.at))
        },
    );
    ranked
        .into_iter()
        .map(|(.., hit)| hit.thread.clone())
        .collect()
}

/// `findSearchTokenRanges`: where the words of `typed` are in a message's excerpt.
pub(super) fn snippet_ranges(text: &str, typed: &str) -> Vec<Range<usize>> {
    let Some(query) = Query::new(typed) else {
        return Vec::new();
    };
    if query.exact && query.tokens.len() > 1 {
        return crate::find::hits(&query.text, text);
    }
    let field = Field::new(text);
    let mut ranges = Vec::new();
    for word in message_words(&query) {
        // Short words count only where a word starts.
        let anywhere = word.len() >= 4 || !word[0].is_alphanumeric();
        let mut at = 0;
        while at + word.len() <= field.text.len() {
            if field.holds(word, at) && (anywhere || field.starts[at]) {
                ranges.push(field.source(&(at..at + word.len())));
                at += word.len();
            } else {
                at += 1;
            }
        }
    }
    merged(ranges)
}

/// `findForMessageMatch`: what find looks for in the thread, and at which message it starts.
pub(super) fn find_at(hit: &messages::Hit, typed: &str) -> FindAt {
    /// `NEAR_LENGTH`: the text around the match tells it from the same words earlier on.
    const NEAR: usize = 120;
    let snippet = hit.snippet.as_str();
    let phrase = is_phrase(hit.quality)
        .then(|| {
            let words = Query::new(typed)?.text;
            crate::find::hits(&words, snippet).into_iter().next()
        })
        .flatten();
    let query = Query::new(typed);
    let mut words: Vec<String> = (query.iter())
        .flat_map(message_words)
        .map(|word| word.iter().collect())
        .collect();
    words.sort_by_key(|word| std::cmp::Reverse(word.chars().count()));
    let shown = phrase.or_else(|| {
        words.iter().find_map(|word| {
            let field = Field::new(snippet);
            let letters: Vec<char> = word.chars().collect();
            let hits = || (0..field.text.len()).filter(|at| field.holds(&letters, *at));
            let whole = |at: &usize| field.starts[*at] && field.ends_word(at + letters.len());
            let at = (hits().find(whole))
                .or_else(|| hits().find(|at| field.starts[*at]))
                .or_else(|| hits().next())?;
            Some(field.source(&(at..at + letters.len())))
        })
    });
    let message = hit.message.clone();
    let Some(shown) = shown else {
        return FindAt {
            query: words.into_iter().next().unwrap_or_else(|| typed.to_owned()),
            message,
            near: None,
        };
    };
    let before: Vec<char> = snippet[..shown.start].chars().rev().take(NEAR).collect();
    let near = serde_json::json!({
        "before": before.into_iter().rev().collect::<String>(),
        "after": snippet[shown.end..].chars().take(NEAR).collect::<String>(),
    });
    FindAt {
        query: snippet[shown].to_owned(),
        message,
        near: Some(near),
    }
}

/// One group's matches, best first, with its given place among the groups.
pub(super) struct Ranked<T> {
    pub group: usize,
    pub items: Vec<(T, Match)>,
}

/// `rankSearchGroups`. `score` also says whether a row is listed last in its group; typos
/// count only when nothing matches at a word's start.
pub(super) fn rank<T: Clone>(
    groups: &[Vec<T>],
    score: impl Fn(&T, bool) -> Option<(Match, bool)>,
) -> Vec<Ranked<T>> {
    let matches = |typos: bool| -> Vec<Vec<(&T, Match, bool)>> {
        let rows = |items: &'_ Vec<T>| -> Vec<(usize, Match, bool)> {
            (items.iter().enumerate())
                .filter_map(|(at, item)| score(item, typos).map(|(found, last)| (at, found, last)))
                .collect()
        };
        groups
            .iter()
            .map(|items| {
                let found = rows(items).into_iter();
                found
                    .map(|(at, found, last)| (&items[at], found, last))
                    .collect()
            })
            .collect()
    };
    let mut found = matches(false);
    if !found.iter().flatten().any(|(_, found, _)| found.strong) {
        found = matches(true);
    }
    let exact_pick = |found: &Match| {
        if found.picked_exactly {
            found.picked_at
        } else {
            0.
        }
    };
    let mut ranked: Vec<(u8, Ranked<T>)> = found
        .into_iter()
        .enumerate()
        .filter(|(_, items)| !items.is_empty())
        .map(|(group, mut items)| {
            items.sort_by(|(_, a, a_last), (_, b, b_last)| {
                a_last
                    .cmp(b_last)
                    .then(b.linked.cmp(&a.linked))
                    .then(class(b.quality).min(2).cmp(&class(a.quality).min(2)))
                    .then(exact_pick(b).total_cmp(&exact_pick(a)))
                    .then(class(b.quality).cmp(&class(a.quality)))
                    .then(b.picked_at.total_cmp(&a.picked_at))
                    .then(b.whole_words.cmp(&a.whole_words))
                    .then(b.score.total_cmp(&a.score))
                    .then(b.usage.total_cmp(&a.usage))
            });
            let best = (items.iter())
                .map(|(_, found, last)| if *last { 0 } else { class(found.group) })
                .max()
                .unwrap_or(0);
            let items = items
                .into_iter()
                .map(|(item, found, _)| (item.clone(), found))
                .collect();
            (best, Ranked { group, items })
        })
        .collect();
    ranked.sort_by_key(|(best, _)| std::cmp::Reverse(*best));
    ranked.into_iter().map(|(_, group)| group).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quality(typed: &str, terms: &[&str], typos: bool) -> Option<f64> {
        let terms: Vec<String> = terms.iter().map(|term| (*term).to_owned()).collect();
        let found = score_terms(&Query::new(typed)?, &terms, typos)?;
        Some(found.quality)
    }

    #[test]
    fn matches_words_as_the_web_does() {
        let vs_code = ["Open in VS Code", "editor"];
        assert_eq!(quality("vscode", &vs_code, false), Some(JOINED_WORDS));
        assert_eq!(quality("inth", &["Find in thread"], false), None);
        assert_eq!(quality("wrap", &["Unwrapped"], false), None);
        assert_eq!(quality("gti hub", &["GitHub"], false), None);
        assert_eq!(quality("githbu", &["GitHub"], true), Some(TYPO));
        assert_eq!(quality("cron", &["Continue"], true), None);
        assert_eq!(quality("zolw", &["Żółw"], false), Some(WHOLE_NAME));
        assert_eq!(quality("\"open vs\"", &vs_code, false), None);
        assert!(quality("\"in vs code\"", &vs_code, false).is_some());
        // A short query finds a keyword only when it is all of it.
        assert_eq!(quality("ed", &vs_code, false), None);
        assert!(quality("edit", &vs_code, false).is_some());
        let start = quality("app", &["Change appearance"], false);
        assert!(start > quality("appe", &["Settings", "appearance"], false));
    }

    #[test]
    fn names_a_linked_item_by_number_key_or_link() {
        let links = [Linked {
            issue: false,
            key: "12".into(),
            name: "#12".into(),
            title: Some("Fix".into()),
            references: vec![
                "acme/widgets#12".into(),
                "https://github.com/acme/widgets/pull/12".into(),
            ],
        }];
        let found = |query: &str| names_linked(query, &links).is_some();
        assert!(found("12") && found("pr 12") && found("#12") && found("acme/widgets#12"));
        assert!(found("https://github.com/acme/widgets/pull/12/files?w=1"));
        assert!(
            !found("issue 12") && !found("1") && !found("https://github.com/acme/widgets/pull/1")
        );
    }
}
