//! The app's words in the language of the "Language" setting, from the web client's own
//! translation files (`build/catalogs.rs` packs them). A text is looked up by its English:
//! `t("Save")`, `tr!("{count} threads", count)`; a text the files do not have stays English.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::hash::{BuildHasherDefault, Hasher};
use std::io::Read as _;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{OnceLock, RwLock};

mod dates;
mod key;
mod languages;
mod plural;
pub use dates::*;
use key::*;
pub use languages::*;

/// 0 is English, then `LANGUAGES` in order.
static LANGUAGE: AtomicU8 = AtomicU8::new(0);
static CATALOGS: [OnceLock<Catalog>; LANGUAGES.len() + 1] = [const { OnceLock::new() }; 11];

const PACKED: [&[u8]; LANGUAGES.len()] = [
    include_bytes!(concat!(env!("OUT_DIR"), "/de.catalog")),
    include_bytes!(concat!(env!("OUT_DIR"), "/es.catalog")),
    include_bytes!(concat!(env!("OUT_DIR"), "/fr.catalog")),
    include_bytes!(concat!(env!("OUT_DIR"), "/ja.catalog")),
    include_bytes!(concat!(env!("OUT_DIR"), "/ko.catalog")),
    include_bytes!(concat!(env!("OUT_DIR"), "/pl.catalog")),
    include_bytes!(concat!(env!("OUT_DIR"), "/pt-BR.catalog")),
    include_bytes!(concat!(env!("OUT_DIR"), "/ru.catalog")),
    include_bytes!(concat!(env!("OUT_DIR"), "/sv.catalog")),
    include_bytes!(concat!(env!("OUT_DIR"), "/zh.catalog")),
];

/// Message keys are hashes already.
#[derive(Default)]
struct Hashed(u64);

impl Hasher for Hashed {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(*byte);
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

type Catalog = HashMap<u64, &'static str, BuildHasherDefault<Hashed>>;

fn read(text: &'static str) -> Catalog {
    text.split(RECORD)
        .filter_map(|record| record.split_once(FIELD))
        .flat_map(|(places, message)| {
            places
                .split(',')
                .filter_map(|place| u64::from_str_radix(place, 16).ok())
                .map(move |place| (place, message))
        })
        .collect()
}

fn catalog() -> &'static Catalog {
    let language = usize::from(current());
    CATALOGS[language].get_or_init(|| {
        let Some(packed) = language.checked_sub(1).map(|at| PACKED[at]) else {
            return read(include_str!(concat!(env!("OUT_DIR"), "/en.catalog")));
        };
        let mut text = String::new();
        // The files are part of the program; one that cannot be read leaves its language English.
        let _ = flate2::read::DeflateDecoder::new(packed).read_to_string(&mut text);
        read(Box::leak(text.into_boxed_str()))
    })
}

#[cfg(test)]
thread_local! {
    /// The language of one test, which must not reach the tests beside it.
    static HERE: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// The place of the language on screen: 0 is English.
fn current() -> u8 {
    #[cfg(test)]
    return HERE.get();
    #[cfg(not(test))]
    LANGUAGE.load(Ordering::Relaxed)
}

/// The tag of the language on screen: "en", "pt-BR".
pub fn language() -> &'static str {
    match current() {
        0 => "en",
        at => LANGUAGES[usize::from(at) - 1],
    }
}

/// `resolveLocale` (`packages/client-runtime/src/locales.ts`).
fn resolve(setting: &str, system: &[String]) -> u8 {
    let supported = |matches: &dyn Fn(&str) -> bool| {
        if matches("en") {
            return Some(0);
        }
        let at = LANGUAGES.iter().position(|tag| matches(tag))?;
        u8::try_from(at + 1).ok()
    };
    if let Some(found) = supported(&|tag| tag == setting) {
        return found;
    }
    system
        .iter()
        .find_map(|tag| {
            let tag = tag.trim().to_lowercase().replace('_', "-");
            let exact = supported(&|known| known.eq_ignore_ascii_case(&tag));
            // The Chinese here is Simplified.
            let traditional = ["zh-hant", "zh-tw", "zh-hk", "zh-mo"]
                .iter()
                .any(|prefix| tag.starts_with(prefix));
            if exact.is_some() || traditional {
                return exact;
            }
            let language = tag.split('-').next().unwrap_or_default().to_owned();
            supported(&|known| known.eq_ignore_ascii_case(&language))
        })
        .unwrap_or(0)
}

/// The languages the system prefers, best first, as Electron lists them on Linux.
fn system_languages() -> Vec<String> {
    let list = std::env::var("LANGUAGE").unwrap_or_default();
    let one = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty());
    list.split(':')
        .map(str::to_owned)
        .chain(one)
        .filter_map(|tag| Some(tag.split(['.', '@']).next()?.to_owned()))
        .filter(|tag| !tag.is_empty())
        .collect()
}

/// `preferredSpeechLanguages`: the same without their regions.
pub fn preferred_languages() -> Vec<String> {
    let short = |tag: String| {
        tag.split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_lowercase()
    };
    let mut languages: Vec<String> = system_languages().into_iter().map(short).collect();
    // What a browser adds of its own.
    languages.push("en".into());
    languages
}

/// Takes the setting over and tells whether the language changed.
pub fn select(setting: &str) -> bool {
    let next = resolve(setting, &system_languages());
    LANGUAGE.swap(next, Ordering::Relaxed) != next
}

fn is_english() -> bool {
    current() == 0
}

/// A text without values. A message that only chooses between words ("pull request" or "merge
/// request") is taken with its `other` words.
pub fn t(english: &'static str) -> &'static str {
    if is_english() {
        return english;
    }
    match catalog().get(&key(english)).copied() {
        Some(text) if text.contains(CHOICE) => settled(text, "other"),
        found => found.unwrap_or(english),
    }
}

/// A message of choices, such as one that says "PR" or "MR", in the words of `branch`.
pub fn choice(english: &'static str, branch: &'static str) -> &'static str {
    match catalog().get(&key(english)).copied() {
        Some(message) => settled(message, branch),
        None => english,
    }
}

/// A message of choices as text, kept for the next draw.
fn settled(message: &'static str, branch: &'static str) -> &'static str {
    type Settled = BTreeMap<(&'static str, &'static str), &'static str>;
    static SETTLED: RwLock<Settled> = RwLock::new(BTreeMap::new());
    let place = (message, branch);
    if let Ok(held) = SETTLED.read()
        && let Some(text) = held.get(&place)
    {
        return text;
    }
    let text: &'static str = written(message, &[("*", branch.to_owned())]).leak();
    if let Ok(mut held) = SETTLED.write() {
        held.insert(place, text);
    }
    text
}

/// A text made of few parts, kept for the places that want one that lives as long as the app.
pub fn once(text: String) -> &'static str {
    static KEPT: RwLock<BTreeMap<String, &'static str>> = RwLock::new(BTreeMap::new());
    if let Ok(held) = KEPT.read()
        && let Some(kept) = held.get(&text)
    {
        return kept;
    }
    let kept: &'static str = text.clone().leak();
    if let Ok(mut held) = KEPT.write() {
        held.insert(text, kept);
    }
    kept
}

fn written(message: &str, values: &[(&str, String)]) -> String {
    let mut writer = Writer {
        values,
        pieces: Vec::new(),
        mark: None,
    };
    writer.write(message, None, true);
    writer.pieces.into_iter().map(|piece| piece.text).collect()
}

/// A counted text of the app's own helpers, which name no value: "1 file", "{n} files".
pub fn counted(count: usize, one: &str, many: &str) -> String {
    let shown = crate::locale::number(count);
    counted_as(count, &shown, one, many)
}

/// The same with the number written as `shown`.
pub fn counted_as(count: usize, shown: &str, one: &str, many: &str) -> String {
    let nameless = key(&format!("{}{FIELD}", many.replace("{n}", "{}")));
    let own = || match count {
        1 => one.replace("{n}", shown),
        _ => many.replace("{n}", shown).replace("{}", shown),
    };
    match catalog().get(&nameless) {
        Some(message) => written(message, &[("*", shown.to_owned())]),
        None => own(),
    }
}

/// The same for a text that is only sometimes one of the app's own, such as a server's label.
pub fn known(text: &str) -> Option<&'static str> {
    (!is_english())
        .then(|| catalog().get(&key(text)).copied())
        .flatten()
}

/// A text from the data exported from the web, in the app's language.
pub fn shown(text: &str) -> String {
    known(text).unwrap_or(text).to_owned()
}

/// A text whose English has more than one meaning, by its own id in the web's files.
pub fn meaning(id: u64, english: &'static str) -> &'static str {
    if is_english() {
        return english;
    }
    catalog().get(&id).copied().unwrap_or(english)
}

/// A text in a table built before the language is known: read by its own id if it has one.
#[derive(Clone, Copy)]
pub struct Word(u64, &'static str);

impl Word {
    pub const fn plain(english: &'static str) -> Self {
        Self(0, english)
    }

    pub const fn meaning(id: u64, english: &'static str) -> Self {
        Self(id, english)
    }

    pub fn shown(self) -> &'static str {
        match self {
            Self(0, english) => t(english),
            Self(id, english) => meaning(id, english),
        }
    }
}

/// A piece of a message: its text, and the number of the markup around it (1 is the first).
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    pub text: String,
    pub mark: Option<u8>,
}

struct Writer<'a> {
    values: &'a [(&'a str, String)],
    pieces: Vec<Piece>,
    mark: Option<u8>,
}

impl Writer<'_> {
    fn value(&self, name: &str) -> &str {
        self.values
            .iter()
            .find(|(known, _)| *known == name || *known == "*")
            .map_or("", |(_, value)| value.as_str())
    }

    fn push(&mut self, text: &str) {
        match self.pieces.last_mut() {
            Some(last) if last.mark == self.mark => last.text.push_str(text),
            _ if text.is_empty() => {}
            _ => self.pieces.push(Piece {
                text: text.to_owned(),
                mark: self.mark,
            }),
        }
    }

    /// Writes `text` up to `end`, or skips it, and returns what follows.
    fn write<'t>(&mut self, mut text: &'t str, end: Option<char>, shown: bool) -> &'t str {
        while let Some(at) = text.find(|letter: char| ('\u{1}'..='\u{7}').contains(&letter)) {
            let (before, rest) = text.split_at(at);
            if shown {
                self.push(before);
            }
            let (mark, rest) = rest.split_at(1);
            let mark = mark.chars().next();
            if mark == end {
                return rest;
            }
            let (name, rest) = rest.split_once(NAME_END).unwrap_or((rest, ""));
            text = match mark {
                Some(VALUE) => {
                    if shown {
                        let value = self.value(name).to_owned();
                        self.push(&value);
                    }
                    rest
                }
                Some(ELEMENT) => {
                    let outer = std::mem::replace(&mut self.mark, name.parse().ok());
                    let rest = self.write(rest, Some(ELEMENT_END), shown);
                    self.mark = outer;
                    rest
                }
                Some(CHOICE) => self.choose(name, rest, shown),
                _ => rest,
            };
        }
        if shown {
            self.push(text);
        }
        ""
    }

    fn choose<'t>(&mut self, name: &str, text: &'t str, shown: bool) -> &'t str {
        let (kind, name) = name.split_at(name.len().min(1));
        let value = self.value(name).to_owned();
        let mut branches = Vec::new();
        let mut rest = text;
        while let Some((branch, body)) = rest.split_once(NAME_END) {
            branches.push((branch, body));
            rest = self.write(body, Some(BRANCH_END), false);
            if let Some(after) = rest.strip_prefix(CHOICE_END) {
                rest = after;
                break;
            }
        }
        let form = match kind {
            "s" => value.clone(),
            _ => plural::form(language(), &value, kind == "o").to_owned(),
        };
        let exact = format!("={value}");
        let find = |wanted: &str| branches.iter().find(|(branch, _)| *branch == wanted);
        if shown
            && let Some((_, body)) = find(&exact)
                .or_else(|| find(&form))
                .or_else(|| find("other"))
        {
            self.write(body, Some(BRANCH_END), true);
        }
        rest
    }
}

/// [`meaning`] of a text with values.
pub fn meant(id: u64, english: &str, values: &[(&str, String)]) -> String {
    let found = catalog().get(&id);
    found.map_or_else(|| plain(english, values), |text| written(text, values))
}

/// The message `english` names with these values, where the files have it.
fn find(english: &str, values: &[(&str, String)]) -> Option<&'static str> {
    let mut names: Vec<&str> = values.iter().map(|(name, _)| *name).collect();
    names.sort_unstable();
    let named = key(&format!("{english}{FIELD}{}", names.join(",")));
    let catalog = catalog();
    catalog
        .get(&named)
        .or_else(|| catalog.get(&key(english)))
        .copied()
}

/// A message of choices whose English the app puts together itself, if the files have it.
pub fn chosen(english: &str, values: &[(&str, String)]) -> Option<String> {
    Some(written(find(english, values)?, values))
}

/// A message with values, in pieces for a renderer that draws its marked parts differently.
pub fn pieces(english: &str, values: &[(&str, String)]) -> Vec<Piece> {
    let found = find(english, values);
    let mut writer = Writer {
        values,
        pieces: Vec::new(),
        mark: None,
    };
    match found {
        Some(message) => {
            writer.write(message, None, true);
        }
        None => {
            let text = plain(english, values);
            writer.push(&text);
        }
    }
    writer.pieces
}

/// A sentence with one marked part: what stands before it, the part, and what follows.
pub fn around(pieces: Vec<Piece>) -> [String; 3] {
    let mut parts = [const { String::new() }; 3];
    for piece in pieces {
        let at = match piece.mark {
            Some(_) => 1,
            None if parts[1].is_empty() => 0,
            None => 2,
        };
        parts[at].push_str(&piece.text);
    }
    parts
}

/// `Intl.ListFormat` with `type: "conjunction"`: "A, B, and C".
pub fn listed(names: &[&str]) -> String {
    let Some((last, before)) = names.split_last() else {
        return String::new();
    };
    if before.is_empty() {
        return (*last).to_owned();
    }
    let (comma, and) = match language() {
        "de" => (", ", " und "),
        "es" => (", ", " y "),
        "fr" => (", ", " et "),
        "ja" => ("、", "、"),
        "ko" => (", ", " 및 "),
        "pl" => (", ", " i "),
        "pt-BR" => (", ", " e "),
        "ru" => (", ", " и "),
        "sv" => (", ", " och "),
        "zh" => ("、", "和"),
        _ if before.len() > 1 => (", ", ", and "),
        _ => (", ", " and "),
    };
    format!("{}{and}{last}", before.join(comma))
}

/// A question and its explanation, which the files keep as one message: split at the line break,
/// else after the question mark.
pub fn question(text: &str) -> (String, String) {
    let cut = text
        .split_once('\n')
        .or_else(|| text.split_once("? "))
        .or_else(|| text.split_once('\u{ff1f}'));
    let Some((title, rest)) = cut else {
        return (text.to_owned(), String::new());
    };
    let mark = &text[title.len()..text.len() - rest.len()];
    (format!("{title}{}", mark.trim()), rest.to_owned())
}

pub fn format(english: &str, values: &[(&str, String)]) -> String {
    let mut pieces = pieces(english, values).into_iter();
    let mut text = pieces.next().map_or(String::new(), |piece| piece.text);
    for piece in pieces {
        text.push_str(&piece.text);
    }
    text
}

/// The English text with its values in place of `{name}` and `{}`.
fn plain(english: &str, values: &[(&str, String)]) -> String {
    let mut out = String::new();
    let mut rest = english;
    let mut unnamed = 0;
    while let Some((before, after)) = rest.split_once('{') {
        let Some((name, after)) = after.split_once('}') else {
            break;
        };
        out.push_str(before);
        let numbered = unnamed.to_string();
        let name = if name.is_empty() {
            unnamed += 1;
            &numbered
        } else {
            name
        };
        if let Some((_, value)) = values.iter().find(|(known, _)| *known == name) {
            out.push_str(value);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

pub fn text(value: &(impl Display + ?Sized)) -> String {
    value.to_string()
}

/// The values of a message: `name`, `name = value`, or `_ = value` for a value of markup, which
/// the files number instead of naming.
#[macro_export]
macro_rules! values {
    (@each [$($done:tt)*] $at:expr;) => { &[$($done)*] };
    (@each [$($done:tt)*] $at:expr; _ = $value:expr $(, $($rest:tt)*)?) => {
        $crate::values!(@each [$($done)* (["0", "1", "2", "3", "4", "5"][$at], $crate::i18n::text(&$value)),] $at + 1; $($($rest)*)?)
    };
    (@each [$($done:tt)*] $at:expr; $name:ident = $value:expr $(, $($rest:tt)*)?) => {
        $crate::values!(@each [$($done)* (stringify!($name), $crate::i18n::text(&$value)),] $at; $($($rest)*)?)
    };
    (@each [$($done:tt)*] $at:expr; $name:ident $(, $($rest:tt)*)?) => {
        $crate::values!(@each [$($done)* (stringify!($name), $crate::i18n::text(&$name)),] $at; $($($rest)*)?)
    };
}

/// A message with values, named as in the web's source: `tr!("Could not open {app}", app)`.
/// A text with plurals or other choices is named by its `other` form.
#[macro_export]
macro_rules! tr {
    ($english:literal $(, $($values:tt)*)?) => {
        $crate::i18n::format($english, $crate::values!(@each [] 0usize; $($($values)*)?))
    };
}

/// `tr!` for one of several messages with the same English, by its id.
#[macro_export]
macro_rules! meant {
    ($id:literal, $english:literal, $($values:tt)*) => {
        $crate::i18n::meant($id, $english, $crate::values!(@each [] 0usize; $($values)*))
    };
}

/// `tr!` in pieces, for a text with bold, linked or code parts.
#[macro_export]
macro_rules! tr_pieces {
    ($english:literal $(, $($values:tt)*)?) => {
        $crate::i18n::pieces($english, $crate::values!(@each [] 0usize; $($($values)*)?))
    };
}

#[cfg(test)]
mod tests;
