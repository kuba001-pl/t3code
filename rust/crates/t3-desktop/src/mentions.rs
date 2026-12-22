//! The composer's trigger menu (`composerTrigger.ts`, `useComposerMenuItems.ts`,
//! `ComposerCommandMenu.tsx`, `ComposerCommandMenuLayer.tsx`): `@` files, folders, projects,
//! threads and models, `/` commands, `$` skills and `#` pull requests, the drawer above the
//! composer, and the text each pick puts in the prompt.

use std::sync::LazyLock;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, BoxShadow, Hsla, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Task, div, point, px,
};

use crate::theme::{RADIUS, RADIUS_2XL, Theme};

/// `PROJECT_PATH_SEARCH_DEBOUNCE_MS`.
pub const SEARCH_DEBOUNCE_MS: u64 = 120;
/// `COMPOSER_PATH_SEARCH_LIMIT`.
pub const SEARCH_LIMIT: u64 = 80;
/// `--chat-composer-drawer-inset`: the drawer is this much narrower than the card on each side.
const DRAWER_INSET: f32 = 22.;
/// How far the drawer tucks under the card's top edge (`1rem + 1px`).
pub const DRAWER_OVERLAP: f32 = 17.;
/// `COMPOSER_THREAD_RESULT_LIMIT`.
const THREAD_LIMIT: usize = 5;
/// `COMPOSER_MODEL_MENTION_LIMIT`.
const MODEL_LIMIT: usize = 8;
/// `matchComposerProjectItems`' cap.
const PROJECT_LIMIT: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Path,
    PullRequest,
    Slash,
    Skill,
}

/// The trigger token ending at the caret: byte range and the query after its sigil.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
    pub query: String,
}

static PUNCT_OR_SYMBOL: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[\p{P}\p{S}]$").expect("punctuation class"));
static CURRENCY: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\p{Sc}$").expect("currency class"));
/// `CURRENCY_AMOUNT_QUERY`.
static CURRENCY_AMOUNT: LazyLock<regex::Regex> = LazyLock::new(|| {
    let amount = r"[0-9][0-9,._]*(?:[kK]|[mMbBtT]n?|[eE][0-9]+)?";
    regex::Regex::new(&format!(
        r#"^\.?{amount}(?:[-–]\p{{Sc}}?(?:{amount})?)?(?:\+[A-Za-z]*|%)?(?:/(?:[0-9]+(?:\.[0-9]+)?)?[A-Za-z]*)*[.,;:!?)*~"'«“‘‹’”»›…]*$"#
    ))
    .expect("currency amount")
});
/// `isLineReferenceQuery` (JS `\w` and `\d` are ASCII).
static LINE_REFERENCE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"[^:]:[0-9]+(?:-[0-9]+)?[^A-Za-z0-9_/\\]*$").expect("line reference")
});
/// `detectComposerPullRequestTrigger`.
static PULL_REQUEST: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?:^|\p{Ps})#([\p{L}\p{N}][\p{L}\p{M}\p{N}_-]*)?$").expect("pull request")
});

/// `SCRIPT_PUNCTUATION`: full-width and Arabic punctuation, which starts a chip without a space.
pub fn script_punctuation(c: char) -> bool {
    matches!(c as u32, 0x3000..=0x303F | 0xFF00..=0xFFEF | 0x060C | 0x061B | 0x061F | 0x06D4)
        && PUNCT_OR_SYMBOL.is_match(c.encode_utf8(&mut [0; 4]))
}

pub fn is_currency(c: char) -> bool {
    CURRENCY.is_match(c.encode_utf8(&mut [0; 4]))
}

/// Positions in `token` a sigil may start at: the start, or right after script punctuation.
fn sigil_starts<'a>(
    token: &'a str,
    sigil: impl Fn(char) -> bool + 'a,
) -> impl Iterator<Item = usize> + 'a {
    let mut previous: Option<char> = None;
    token.char_indices().filter_map(move |(at, c)| {
        let starts = sigil(c) && previous.is_none_or(script_punctuation);
        previous = Some(c);
        starts.then_some(at)
    })
}

enum Skill {
    Found(Trigger),
    Money,
    None,
}

/// `detectComposerSkillTrigger`.
fn skill_trigger(token: &str, token_start: usize, cursor: usize) -> Skill {
    for at in sigil_starts(token, is_currency) {
        let sigil = token[at..].chars().next().map_or(1, char::len_utf8);
        let rest = &token[at + sigil..];
        if rest.chars().any(script_punctuation) {
            continue;
        }
        if CURRENCY_AMOUNT.is_match(rest) {
            return Skill::Money;
        }
        return Skill::Found(Trigger {
            kind: Kind::Skill,
            start: token_start + at,
            end: cursor,
            query: rest.to_owned(),
        });
    }
    Skill::None
}

/// `detectComposerPathTrigger`.
fn path_trigger(token: &str, token_start: usize, cursor: usize) -> Option<Trigger> {
    for at in sigil_starts(token, |c| c == '@') {
        let rest = &token[at + 1..];
        let mut chars = rest.chars().peekable();
        let mut blocked = false;
        while let Some(c) = chars.next() {
            if script_punctuation(c) && chars.peek() == Some(&'@') {
                blocked = true;
                break;
            }
        }
        if blocked {
            continue;
        }
        if LINE_REFERENCE.is_match(rest) {
            return None;
        }
        return Some(Trigger {
            kind: Kind::Path,
            start: token_start + at,
            end: cursor,
            query: rest.to_owned(),
        });
    }
    None
}

/// `detectComposerTrigger`.
pub fn detect(text: &str, cursor: usize) -> Option<Trigger> {
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let before = &text[..cursor];
    let token_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let token = &before[token_start..];
    if let Some(query) = token.strip_prefix('/') {
        // `isPathWord`: a second slash anywhere in the word makes it a path.
        let word_end = text[cursor..]
            .char_indices()
            .find(|(_, c)| c.is_whitespace())
            .map_or(text.len(), |(at, _)| cursor + at);
        if text[token_start + 1..word_end].contains(['/', '\\']) {
            return None;
        }
        return Some(Trigger {
            kind: Kind::Slash,
            start: token_start,
            end: cursor,
            query: query.to_owned(),
        });
    }
    let opens_other = token.starts_with('@') || token.chars().next().is_some_and(is_currency);
    if !opens_other && let Some(found) = PULL_REQUEST.captures(token) {
        let query = found.get(1).map_or("", |m| m.as_str());
        return Some(Trigger {
            kind: Kind::PullRequest,
            start: cursor - query.len() - 1,
            end: cursor,
            query: query.to_owned(),
        });
    }
    match skill_trigger(token, token_start, cursor) {
        Skill::Found(trigger) => return Some(trigger),
        Skill::Money => return None,
        Skill::None => {}
    }
    path_trigger(token, token_start, cursor)
}

/// `serializeComposerFileLink`: `[basename](encodedPath)`.
pub fn file_link(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let mut label = String::new();
    for c in base.chars() {
        match c {
            '[' => label.push_str("&#91;"),
            ']' => label.push_str("&#93;"),
            '\\' | '*' | '_' | '~' | '&' | '`' | '<' => {
                label.push('\\');
                label.push(c);
            }
            c => label.push(c),
        }
    }
    let destination = encode_destination(path);
    let rooted = path.starts_with(['/', '\\'])
        || (path.len() > 2
            && path.as_bytes()[1] == b':'
            && matches!(path.as_bytes()[2], b'/' | b'\\'));
    let scheme = path.split_once(':').is_some_and(|(prefix, _)| {
        let mut chars = prefix.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    if !path.is_empty() && !rooted && scheme {
        format!("[{label}](./{destination})")
    } else {
        format!("[{label}]({destination})")
    }
}

/// `encodeURI`, then `( ) & # ? \` percent-encoded too (`encodeMarkdownLinkDestination`).
pub(crate) fn encode_destination(path: &str) -> String {
    let mut out = String::new();
    for byte in path.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b';' | b','
                    | b'/'
                    | b':'
                    | b'@'
                    | b'='
                    | b'+'
                    | b'$'
                    | b'-'
                    | b'_'
                    | b'.'
                    | b'!'
                    | b'~'
                    | b'*'
                    | b'\''
            );
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `sanitizeComposerContextLabel`: no brackets, backslashes or line breaks, spaces collapsed,
/// at most 80 UTF-16 units.
pub fn context_label(label: &str, kind: &str) -> String {
    let cleaned: String = label
        .chars()
        .map(|c| {
            if matches!(c, '[' | ']' | '\\' | '\r' | '\n') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let normalized = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut units = 0;
    let mut out = String::new();
    for c in normalized.chars() {
        units += c.len_utf16();
        if units > COMPOSER_CONTEXT_LABEL_MAX_CHARS {
            break;
        }
        out.push(c);
    }
    let out = out.trim_end().to_owned();
    if out.is_empty() { kind.to_owned() } else { out }
}

/// `COMPOSER_CONTEXT_LABEL_MAX_CHARS`.
const COMPOSER_CONTEXT_LABEL_MAX_CHARS: usize = 80;

/// `formatComposerContextReference` for a thread: `[title](t3-context://v1/thread/thread_<id>)`.
pub fn thread_reference(thread_id: &str, title: &str) -> String {
    format!(
        "[{}](t3-context://v1/thread/thread_{thread_id})",
        context_label(title, "thread")
    )
}

/// A `projects.searchEntries` row.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub path: String,
    pub directory: bool,
}

/// What a row inserts and how it looks.
#[derive(Clone, Debug, PartialEq)]
pub enum ItemKind {
    /// A file or folder (also a project root, `matchComposerProjectItems`).
    Path {
        path: String,
        directory: bool,
    },
    Thread {
        thread_id: String,
        project_id: String,
        title: String,
    },
    Model {
        instance_id: String,
        model: String,
    },
    /// A built-in slash command (`/model`).
    Command(&'static str),
    /// A provider's own slash command.
    ProviderCommand(String),
    Skill {
        name: String,
        slash: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub kind: ItemKind,
    pub label: String,
    pub description: String,
}

impl Item {
    pub fn path(entry: &Entry) -> Self {
        let (parent, label) = entry
            .path
            .rsplit_once('/')
            .map_or(("", entry.path.as_str()), |(parent, label)| (parent, label));
        Self {
            id: format!(
                "path:{}:{}",
                if entry.directory { "directory" } else { "file" },
                entry.path
            ),
            kind: ItemKind::Path {
                path: entry.path.clone(),
                directory: entry.directory,
            },
            label: label.to_owned(),
            description: parent.to_owned(),
        }
    }

    /// The prompt text that replaces the trigger, trailing space included; `None` for commands
    /// that act instead of inserting (`/model`).
    pub fn replacement(&self) -> Option<String> {
        Some(match &self.kind {
            ItemKind::Path { path, .. } => format!("{} ", file_link(path)),
            ItemKind::Thread {
                thread_id, title, ..
            } => format!("{} ", thread_reference(thread_id, title)),
            ItemKind::Model { instance_id, model } => format!("model:{instance_id}/{model} "),
            ItemKind::Command("model") => return None,
            ItemKind::Command(name) => format!("/{name} "),
            ItemKind::ProviderCommand(name) => format!("/{name} "),
            ItemKind::Skill { name, .. } => format!("${name} "),
        })
    }
}

/// `foldSearchQuery` without the exact-phrase quoting: lowercase words.
pub fn fold(query: &str) -> String {
    query
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A thread title against the folded query: every query word must start a word of the title
/// (a whole word ranks above a prefix). `scoreThreadSearch`, reduced to titles.
pub fn score_title(title: &str, query: &str) -> Option<f32> {
    let title = title.to_lowercase();
    let words: Vec<&str> = title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let mut total = 0.;
    for token in query.split_whitespace() {
        let token: String = token.chars().filter(|c| c.is_alphanumeric()).collect();
        if token.is_empty() {
            continue;
        }
        let best = words
            .iter()
            .filter_map(|word| {
                if *word == token {
                    Some(1.)
                } else if word.starts_with(&token) {
                    Some(0.8)
                } else {
                    None
                }
            })
            .fold(None, |best: Option<f32>, q| {
                Some(best.map_or(q, |b| b.max(q)))
            })?;
        total += best;
    }
    Some(total)
}

/// `scoreQueryMatch` (`searchRanking.ts`); value and query lowercased and trimmed.
#[allow(clippy::too_many_arguments)]
pub fn score_query(
    value: &str,
    query: &str,
    exact: i64,
    prefix: Option<i64>,
    boundary: Option<i64>,
    includes: Option<i64>,
    fuzzy: Option<i64>,
    markers: &[&str],
    ignore_position: bool,
) -> Option<i64> {
    if value.is_empty() || query.is_empty() {
        return None;
    }
    let len = |s: &str| s.encode_utf16().count() as i64;
    let penalty = if ignore_position {
        0
    } else {
        (len(value) - len(query)).clamp(0, 64)
    };
    if value == query {
        return Some(exact);
    }
    if let Some(base) = prefix
        && value.starts_with(query)
    {
        return Some(base + penalty);
    }
    if let Some(base) = boundary {
        let found = markers
            .iter()
            .filter_map(|marker| {
                value
                    .find(&format!("{marker}{query}"))
                    .map(|at| len(&value[..at]) + len(marker))
            })
            .min();
        if let Some(at) = found {
            return Some(base + if ignore_position { 0 } else { at * 2 } + penalty);
        }
    }
    if let Some(base) = includes
        && let Some(at) = value.find(query)
    {
        return Some(
            base + if ignore_position {
                0
            } else {
                len(&value[..at]) * 2
            } + penalty,
        );
    }
    let base = fuzzy?;
    subsequence(value, query, ignore_position).map(|score| base + score)
}

/// `scoreSubsequenceMatch`.
fn subsequence(value: &str, query: &str, ignore_position: bool) -> Option<i64> {
    let value: Vec<char> = value.chars().collect();
    let query: Vec<char> = query.chars().collect();
    let mut qi = 0;
    let (mut first, mut previous, mut gaps) = (None, None::<usize>, 0i64);
    for (vi, c) in value.iter().enumerate() {
        if Some(c) != query.get(qi) {
            continue;
        }
        first.get_or_insert(vi);
        if let Some(previous) = previous {
            gaps += (vi - previous - 1) as i64;
        }
        previous = Some(vi);
        qi += 1;
        if qi == query.len() {
            let first = first.unwrap_or(vi);
            let span = (vi - first + 1) as i64 - query.len() as i64;
            if ignore_position {
                return Some(gaps * 3 + span);
            }
            let length = (value.len() as i64 - query.len() as i64).min(64);
            return Some(first as i64 * 2 + gaps * 3 + span + length);
        }
    }
    None
}

/// A model the `@` menu can offer.
pub struct ModelCandidate {
    pub instance_id: String,
    pub slug: String,
    pub name: String,
    pub short_name: Option<String>,
    pub sub_provider: Option<String>,
    pub driver: String,
    pub provider_name: String,
}

/// `rankComposerModelMentions` + `rankModelPickerSearch`: every query word starts a word of
/// the model's names, then picker scoring, best first, at most eight; a bare `@` or one
/// letter matches none.
pub fn rank_models(candidates: &[ModelCandidate], query: &str) -> Vec<usize> {
    let lower = query.to_lowercase();
    let spaced = lower
        .split([':', '/'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned();
    let unhyphenated = spaced
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if unhyphenated.chars().filter(|c| !c.is_whitespace()).count() < 2 {
        return Vec::new();
    }
    let variants = if unhyphenated == spaced {
        vec![spaced]
    } else {
        vec![spaced, unhyphenated]
    };
    for words in variants {
        let tokens: Vec<&str> = words.split_whitespace().collect();
        let mut ranked: Vec<(i64, usize)> = Vec::new();
        for (index, model) in candidates.iter().enumerate() {
            let fields = [
                Some(model.name.as_str()),
                model.short_name.as_deref(),
                Some(model.slug.as_str()),
                model.sub_provider.as_deref(),
                Some(model.driver.as_str()),
                Some(model.provider_name.as_str()),
            ];
            let haystack = fields
                .iter()
                .flatten()
                .copied()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            let starts_word = |token: &str| {
                haystack.match_indices(token).any(|(at, _)| {
                    haystack[..at]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !c.is_alphanumeric())
                })
            };
            if !tokens.iter().all(|token| starts_word(token)) {
                continue;
            }
            if let Some(score) = score_model(model, &words) {
                ranked.push((score, index));
            }
        }
        ranked.sort_by_key(|(score, index)| (*score, *index));
        if !ranked.is_empty() {
            return ranked
                .into_iter()
                .take(MODEL_LIMIT)
                .map(|(_, index)| index)
                .collect();
        }
    }
    Vec::new()
}

/// `scoreModelPickerSearch`.
fn score_model(model: &ModelCandidate, query: &str) -> Option<i64> {
    let norm = |s: &str| s.trim().to_lowercase();
    let tokens: Vec<&str> = query.split_whitespace().collect();
    if tokens.is_empty() {
        return Some(0);
    }
    let joined = tokens.join(" ");
    let collapse = |s: &str| norm(s).split_whitespace().collect::<Vec<_>>().join(" ");
    if joined == collapse(&model.name)
        || joined == collapse(model.short_name.as_deref().unwrap_or(""))
    {
        return Some(-1000);
    }
    let search_text = norm(
        &[
            Some(model.name.as_str()),
            model.short_name.as_deref(),
            model.sub_provider.as_deref(),
            Some(model.driver.as_str()),
            Some(model.provider_name.as_str()),
        ]
        .iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" "),
    );
    let fields: Vec<(String, i64)> = [
        Some(model.name.clone()),
        model.short_name.clone(),
        model.sub_provider.clone(),
        Some(model.driver.clone()),
        Some(model.provider_name.clone()),
        Some(search_text),
        Some(model.slug.clone()),
    ]
    .into_iter()
    .enumerate()
    .filter_map(|(index, value)| {
        value
            .filter(|v| !v.is_empty())
            .map(|v| (norm(&v), index as i64 * 10))
    })
    .collect();
    let mut score = 0;
    for token in tokens {
        let best = fields
            .iter()
            .filter_map(|(field, base)| {
                score_query(
                    field,
                    token,
                    *base,
                    Some(base + 2),
                    Some(base + 4),
                    Some(base + 6),
                    (token.chars().count() >= 3).then_some(base + 100),
                    &[" ", "-", "_", "/"],
                    true,
                )
            })
            .min()?;
        score += best;
    }
    Some(score)
}

/// `searchSlashCommandItems` over the built-in and provider commands (`/model` first).
pub fn rank_commands(items: Vec<Item>, query: &str) -> Vec<Item> {
    let query = query.trim().trim_start_matches('/').to_lowercase();
    if query.is_empty() {
        return items;
    }
    let mut ranked: Vec<(i64, String, Item)> = items
        .into_iter()
        .filter_map(|item| {
            let (primary, tie) = match &item.kind {
                ItemKind::Command(command) => (command.to_string(), format!("0\0{command}")),
                ItemKind::ProviderCommand(name) => (name.to_lowercase(), format!("1\0{name}")),
                ItemKind::Skill { name, .. } => (name.to_lowercase(), format!("2\0{name}")),
                _ => return None,
            };
            let description = item.description.to_lowercase();
            let score = [
                score_query(
                    &primary,
                    &query,
                    0,
                    Some(2),
                    Some(4),
                    Some(6),
                    Some(100),
                    &["-", "_", "/"],
                    false,
                ),
                score_query(
                    &description,
                    &query,
                    20,
                    Some(22),
                    Some(24),
                    Some(26),
                    None,
                    &[" ", "-", "_", "/"],
                    false,
                ),
            ]
            .into_iter()
            .flatten()
            .min()?;
            Some((score, tie, item))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, _, item)| item).collect()
}

/// The open menu: its trigger, the rows for it, the path search behind `@`, and the highlight.
#[derive(Default)]
pub struct Mentions {
    pub trigger: Option<Trigger>,
    /// Escape closed the trigger starting here; typing on in it keeps it closed.
    pub dismissed_at: Option<usize>,
    pub entries: Vec<Entry>,
    /// The query the entries answer, so a newer search keeps the old rows until it lands.
    pub answered: Option<String>,
    pub loading: bool,
    pub items: Vec<Item>,
    pub highlight: usize,
    pub search: Option<Task<()>>,
}

impl Mentions {
    pub fn open(&self) -> bool {
        self.trigger.is_some()
    }

    pub fn kind(&self) -> Option<Kind> {
        self.trigger.as_ref().map(|trigger| trigger.kind)
    }

    /// Follows the text: returns the `@` query to search when it changed.
    pub fn follow(&mut self, text: &str, cursor: usize) -> Option<String> {
        let trigger = detect(text, cursor);
        if let (Some(dismissed), Some(trigger)) = (self.dismissed_at, &trigger)
            && trigger.start == dismissed
        {
            self.trigger = None;
            return None;
        }
        self.dismissed_at = None;
        let key = |t: &Option<Trigger>| t.as_ref().map(|t| (t.kind, t.query.clone()));
        let changed = key(&trigger) != key(&self.trigger);
        let reopened = trigger.is_some() && self.trigger.is_none();
        let was_path = self.kind() == Some(Kind::Path);
        self.trigger = trigger;
        if self.kind() != Some(Kind::Path) {
            self.search = None;
            self.loading = false;
            if was_path {
                self.entries.clear();
                self.answered = None;
            }
        }
        self.trigger.as_ref()?;
        if changed || reopened {
            self.highlight = 0;
            if self.kind() == Some(Kind::Path) {
                return self.trigger.as_ref().map(|t| t.query.clone());
            }
        }
        None
    }

    pub fn dismiss(&mut self) {
        self.dismissed_at = self.trigger.as_ref().map(|t| t.start);
        self.trigger = None;
        self.search = None;
        self.loading = false;
    }

    pub fn close(&mut self) {
        self.trigger = None;
        self.dismissed_at = None;
        self.search = None;
        self.loading = false;
    }

    pub fn move_highlight(&mut self, down: bool) {
        let count = self.items.len();
        if count > 0 {
            self.highlight = if down {
                (self.highlight + 1) % count
            } else {
                (self.highlight + count - 1) % count
            };
        }
    }

    pub fn highlighted(&self) -> Option<usize> {
        (!self.items.is_empty()).then(|| self.highlight.min(self.items.len() - 1))
    }

    /// The text shown when there are no rows (`ComposerCommandMenu`'s empty state and
    /// `useComposerMenuItems`' `emptyState`).
    pub fn empty_text(&self, pull_requests_available: bool) -> &'static str {
        match self.kind() {
            Some(Kind::Path) if self.loading || self.answered.is_none() => {
                "Searching workspace files..."
            }
            Some(Kind::Path) => "No matching files or folders.",
            Some(Kind::Skill) => "No skills found. Try / to browse provider commands.",
            Some(Kind::PullRequest) if !pull_requests_available => {
                "Pull requests are not available for this project."
            }
            Some(Kind::PullRequest) => "No pull requests found in this repository.",
            _ => "No matching command.",
        }
    }
}

/// `ComposerBanner.Surface` (attached): the glass behind the list, opaque here since GPUI has no
/// backdrop blur, so it is the 80% surface over the canvas.
fn surface(theme: &Theme) -> (Hsla, Hsla, BoxShadow) {
    let over = |top: Hsla, under: Hsla| {
        let top = top.to_rgb();
        let under = under.to_rgb();
        let mix = |a: f32, b: f32| a * 0.8 + b * 0.2;
        Hsla::from(gpui_kit::Rgba {
            r: mix(top.r, under.r),
            g: mix(top.g, under.g),
            b: mix(top.b, under.b),
            a: 1.,
        })
    };
    if theme.is_dark() {
        (
            over(theme.card, theme.background),
            gpui_kit::white().opacity(0.05),
            BoxShadow {
                color: gpui_kit::black().opacity(0.75),
                offset: point(px(0.), px(14.)),
                blur_radius: px(32.),
                spread_radius: px(-18.),
                inset: false,
            },
        )
    } else {
        (
            over(theme.card, theme.background),
            theme.foreground.opacity(0.08),
            BoxShadow {
                color: gpui_kit::black().opacity(0.05),
                offset: point(px(0.), px(1.)),
                blur_radius: px(2.),
                spread_radius: px(0.),
                inset: false,
            },
        )
    }
}

/// The drawer, positioned with its bottom edge [`DRAWER_OVERLAP`] below the anchor it sits in
/// (a zero-height box at the card's top edge). `icons` has one leading icon (or none) per item;
/// rows report clicks and hovers by index.
/// `max-h-72`.
const LIST_MAX: f32 = 288.;
/// `--fade-size: 1.5rem`.
const FADE: f32 = 24.;

/// Scrolls the menu so row `index` sits clear of the fades (`scroll-p-[--fade-size]`), as the
/// web's `scrollIntoView({ block: "nearest" })` does; rows are 28px under 8px of padding.
pub fn reveal(list: &gpui_kit::ScrollHandle, index: usize, count: usize) {
    let overflow = (count as f32 * ROW + 2. * PAD - LIST_MAX).max(0.);
    let scrolled = -f32::from(list.offset().y);
    let top = PAD + index as f32 * ROW;
    let next = if top - FADE < scrolled {
        top - FADE
    } else if top + ROW + FADE > scrolled + LIST_MAX {
        top + ROW + FADE - LIST_MAX
    } else {
        scrolled
    };
    list.set_offset(point(px(0.), px(-next.clamp(0., overflow))));
}

const ROW: f32 = 28.;
const PAD: f32 = 8.;

pub fn drawer(
    mentions: &Mentions,
    icons: Vec<Option<AnyElement>>,
    empty: &'static str,
    theme: &Theme,
    list: &gpui_kit::ScrollHandle,
    on_pick: impl Fn(usize, &mut gpui_kit::Window, &mut gpui_kit::App) + Clone + 'static,
    on_hover: impl Fn(usize, &mut gpui_kit::Window, &mut gpui_kit::App) + Clone + 'static,
) -> AnyElement {
    let (bg, border, shadow) = surface(theme);
    let secondary = theme.muted_foreground;
    let slash = mentions.kind() == Some(Kind::Slash);
    let rows = mentions
        .items
        .iter()
        .zip(icons)
        .enumerate()
        .map(|(index, (item, icon))| {
            let active = index == mentions.highlight;
            let pick = on_pick.clone();
            let hover = on_hover.clone();
            let label = match &item.kind {
                ItemKind::Skill { name, slash: true } if slash => div()
                    .flex()
                    .child(div().text_color(secondary).child("/skill:"))
                    .child(name.clone())
                    .into_any_element(),
                _ => item.label.clone().into_any_element(),
            };
            div()
                .id(("mention", index))
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                // `min-h-7 py-1.5` around 16px of content.
                .h(px(28.))
                .px_2()
                .rounded(RADIUS)
                .cursor_pointer()
                .text_sm()
                .text_color(theme.foreground)
                .when(active, |row| row.bg(theme.accent))
                .on_hover(move |hovered, window, cx| {
                    if *hovered {
                        hover(index, window, cx);
                    }
                })
                .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                    // The editor keeps focus (`preventDefault` on mousedown).
                    window.prevent_default();
                })
                .on_click(move |_, window, cx| pick(index, window, cx))
                .children(icon)
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_none()
                                .max_w(gpui_kit::relative(0.45))
                                .truncate()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(secondary)
                                .child(item.description.clone()),
                        ),
                )
        });
    let status = mentions.items.is_empty().then_some(empty);
    div()
        .absolute()
        .left(px(DRAWER_INSET))
        .right(px(DRAWER_INSET))
        .bottom(px(-DRAWER_OVERLAP))
        .child(
            div()
                .flex()
                .flex_col()
                .pb(px(DRAWER_OVERLAP))
                .rounded_t(RADIUS_2XL)
                .border_1()
                .border_b_0()
                .border_color(border)
                .bg(bg)
                .shadow(vec![shadow])
                .when_some(status, |drawer, status| {
                    drawer.child(
                        div()
                            .px_5()
                            .pt(px(14.))
                            .pb_7()
                            .text_xs()
                            .text_color(secondary)
                            .child(status),
                    )
                })
                .when(status.is_none(), |drawer| {
                    // `ScrollArea scrollFade`: the list fades out over 24px (or what is left to
                    // scroll, if less) at each edge it can still scroll past. Rows are 28px in an
                    // 8px-padded list, so the overflow is known before layout.
                    let content = mentions.items.len() as f32 * ROW + 2. * PAD;
                    let overflow = (content - LIST_MAX).max(0.);
                    let scrolled = (-f32::from(list.offset().y)).clamp(0., overflow);
                    let top = scrolled.min(FADE);
                    let bottom = (overflow - scrolled).min(FADE);
                    let clear = bg.opacity(0.);
                    let fade = |angle: f32, size: f32| {
                        div().absolute().left_0().right_0().h(px(size)).bg(
                            gpui_kit::linear_gradient(
                                angle,
                                gpui_kit::linear_color_stop(clear, 0.),
                                gpui_kit::linear_color_stop(bg, 1.),
                            ),
                        )
                    };
                    drawer.child(
                        div()
                            .relative()
                            .child(
                                div()
                                    .id("mention-list")
                                    .max_h(px(LIST_MAX))
                                    .overflow_y_scroll()
                                    .track_scroll(list)
                                    .p_2()
                                    .flex()
                                    .flex_col()
                                    .children(rows),
                            )
                            .when(top > 0., |list| list.child(fade(0., top).top_0()))
                            .when(bottom > 0., |list| {
                                list.child(fade(180., bottom).bottom_0())
                            }),
                    )
                }),
        )
        .into_any_element()
}

/// The row icons that need no session: files and folders, threads' speech bubbles.
pub fn plain_icon(item: &Item, theme: &Theme) -> Option<AnyElement> {
    use crate::ui::icon;
    match &item.kind {
        ItemKind::Path {
            directory: true, ..
        } => Some(icon("folder", px(16.), theme.icon_muted).into_any_element()),
        ItemKind::Path { path, .. } => {
            let (name, light, dark) = crate::file_icons::file_icon(path);
            let rgb = if theme.is_dark() { dark } else { light };
            Some(icon(name, px(16.), gpui_kit::rgb(rgb).into()).into_any_element())
        }
        ItemKind::Thread { .. } => {
            Some(icon("messages-square", px(16.), theme.muted_foreground).into_any_element())
        }
        _ => None,
    }
}

/// `THREAD_LIMIT` and `PROJECT_LIMIT` for the composer's own matching.
pub const fn limits() -> (usize, usize) {
    (THREAD_LIMIT, PROJECT_LIMIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind_query(text: &str) -> Option<(Kind, String)> {
        detect(text, text.len()).map(|t| (t.kind, t.query))
    }

    #[test]
    fn triggers_follow_the_caret_token() {
        assert_eq!(
            detect("see @src/ap", 11),
            Some(Trigger {
                kind: Kind::Path,
                start: 4,
                end: 11,
                query: "src/ap".into()
            })
        );
        assert_eq!(kind_query("@"), Some((Kind::Path, String::new())));
        assert_eq!(kind_query("mail a@b"), None);
        assert_eq!(kind_query("@foo.ts:12-20"), None);
        assert_eq!(detect("@foo bar", 8), None);
        assert_eq!(kind_query("/"), Some((Kind::Slash, String::new())));
        assert_eq!(kind_query("/mod"), Some((Kind::Slash, "mod".into())));
        assert_eq!(kind_query("/src/a.ts"), None);
        assert_eq!(
            kind_query("fix #"),
            Some((Kind::PullRequest, String::new()))
        );
        assert_eq!(kind_query("(#12"), Some((Kind::PullRequest, "12".into())));
        assert_eq!(kind_query("$"), Some((Kind::Skill, String::new())));
        assert_eq!(kind_query("use $rev"), Some((Kind::Skill, "rev".into())));
        assert_eq!(kind_query("costs $5"), None);
        assert_eq!(kind_query("$20/month"), None);
        assert_eq!(kind_query("请看，@src"), Some((Kind::Path, "src".into())));
        assert_eq!(
            kind_query("请用，$review"),
            Some((Kind::Skill, "review".into()))
        );
    }

    #[test]
    fn links_match_the_web_serializer() {
        assert_eq!(file_link("src/index.ts"), "[index.ts](src/index.ts)");
        assert_eq!(
            file_link("docs/my notes.md"),
            "[my notes.md](docs/my%20notes.md)"
        );
        assert_eq!(
            file_link("a/b_[1].md"),
            "[b\\_&#91;1&#93;.md](a/b_%5B1%5D.md)"
        );
        assert_eq!(file_link("c:file"), "[c:file](./c:file)");
        assert_eq!(
            thread_reference("c38c", "Run [the] tests"),
            "[Run the tests](t3-context://v1/thread/thread_c38c)"
        );
    }

    #[test]
    fn models_need_two_letters_and_word_starts() {
        let model = |slug: &str, name: &str| ModelCandidate {
            instance_id: "devReplay".into(),
            slug: slug.into(),
            name: name.into(),
            short_name: None,
            sub_provider: None,
            driver: "acpRegistry".into(),
            provider_name: "Replay (dev)".into(),
        };
        let models = [
            model("showcase", "Showcase"),
            model("multi-turn", "Multi turn"),
        ];
        assert!(rank_models(&models, "s").is_empty());
        assert_eq!(rank_models(&models, "showc"), vec![0]);
        assert_eq!(rank_models(&models, "replay"), vec![0, 1]);
        assert_eq!(rank_models(&models, "turn"), vec![1]);
        assert!(rank_models(&models, "urn").is_empty());
    }
}
