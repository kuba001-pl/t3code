//! What a release says it changes (`releaseNotes.ts`): the notes come as GitHub's HTML or as
//! Markdown, and the card shows a few lines of each release.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};

use super::state::Track;

const RELEASES_SHOWN: usize = 6;
const ITEMS_SHOWN: usize = 8;
const ITEM_LENGTH: usize = 220;

/// As the release names it.
#[derive(Debug, Deserialize)]
pub struct RawNote {
    pub version: String,
    pub note: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseNote {
    pub version: String,
    pub items: Vec<String>,
    pub total_items: usize,
    /// A time, or only the day a nightly version names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub released_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intro: Option<String>,
    /// "275 changes from 22 contributors", in written summaries only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer: Option<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Notes {
    pub releases: Vec<ReleaseNote>,
    pub omitted: usize,
}

macro_rules! pattern {
    ($name:ident, $pattern:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect("a pattern"));
    };
}

pattern!(BREAK, r"(?i)<br\s*/?>");
pattern!(LIST_ITEM, r"(?i)<li\b[^>]*>");
pattern!(HEADING, r"(?i)<h([1-6])\b[^>]*>");
pattern!(BLOCK_END, r"(?i)</(?:p|div|li|h[1-6]|ul|ol|blockquote)>");
pattern!(STRONG, r"(?i)</?(?:strong|b)\b[^>]*>");
pattern!(TAG, r"<[^>]*>");
pattern!(LINK, r"\[([^\]]+)\]\([^)]+\)");
pattern!(ENTITY, r"&([a-zA-Z]+|#\d+|#x[0-9a-fA-F]+);");
pattern!(BOLD, r"\*\*([^*]+)\*\*");
pattern!(SPACE, r"\s+");
pattern!(PULLS, r"\s*\((?:#\d+(?:,\s*)?)+\)\.?$");
pattern!(MORE, r"^### Plus \d+ more ");
pattern!(TITLE, r"^#{1,6}\s+");
pattern!(STATS, r"^v\S+ · ");
pattern!(BULLET, r"^[-*]\s+");
pattern!(NUMBER, r"^\d+[.)]\s+");
pattern!(RANGE, r"^full changelog: \S+\.\.\.\S+$");
// Written summaries fold GitHub's own list under exactly this.
pattern!(
    FULL_LIST,
    r"(?i)<details>\s*<summary>\s*Full changelog\s*</summary>"
);
pattern!(
    BUILD_DAY,
    r"-(?:nightly|preview)\.(\d{4})(\d{2})(\d{2})\.\d+$"
);

fn decode(entity: &Captures) -> String {
    let name = &entity[1];
    let number = match name.strip_prefix("#x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => name
            .strip_prefix('#')
            .and_then(|digits| digits.parse().ok()),
    };
    let known = match name {
        "amp" => Some('&'),
        "apos" => Some('\''),
        "gt" => Some('>'),
        "lt" => Some('<'),
        "nbsp" => Some(' '),
        "quot" => Some('"'),
        _ => number.and_then(char::from_u32),
    };
    known.map_or_else(|| entity[0].to_owned(), String::from)
}

fn without_bold(text: &str) -> Cow<'_, str> {
    BOLD.replace_all(text, "$1")
}

fn without_markup(text: &str) -> String {
    let text = BREAK.replace_all(text, "\n");
    let text = LIST_ITEM.replace_all(&text, "\n- ");
    let text = HEADING.replace_all(&text, |level: &Captures| {
        format!("\n{} ", "#".repeat(level[1].parse().unwrap_or(1)))
    });
    let text = BLOCK_END.replace_all(&text, "\n");
    let text = STRONG.replace_all(&text, "**");
    let text = TAG.replace_all(&text, "");
    let text = LINK.replace_all(&text, "$1");
    ENTITY.replace_all(&text, decode).into_owned()
}

fn shortened(item: String) -> String {
    let units = |text: &str| text.encode_utf16().count();
    if units(&item) <= ITEM_LENGTH {
        return item;
    }
    let mut kept = String::new();
    let mut length = 0;
    for letter in item.chars() {
        length += letter.len_utf16();
        if length > ITEM_LENGTH - 3 {
            break;
        }
        kept.push(letter);
    }
    format!("{}...", kept.trim_end())
}

/// Older ones have a paragraph of highlights followed by a list of fixes.
fn read_summary(summary: &str) -> ReleaseNote {
    let mut read = ReleaseNote::default();
    let mut intro: Vec<String> = Vec::new();
    for line in without_markup(summary).lines() {
        let line = SPACE.replace_all(line.trim(), " ");
        let line = PULLS.replace(&line, "");
        let line = line.trim();
        let plain = without_bold(line);
        if MORE.is_match(&plain) {
            read.footer = Some(plain[4..].to_owned());
        } else if plain.is_empty() || TITLE.is_match(&plain) {
        } else if read.stats.is_none() && STATS.is_match(&plain) {
            read.stats = plain.split_once(" · ").map(|(_, stats)| stats.to_owned());
        } else if let Some(bullet) = BULLET.find(line) {
            read.items.push(line[bullet.end()..].to_owned());
        } else {
            intro.push(plain.into_owned());
        }
    }
    read.total_items = read.items.len() + intro.len();
    read.intro = (!intro.is_empty()).then(|| intro.join(" "));
    read
}

fn read(note: &str) -> ReleaseNote {
    if let Some(list) = FULL_LIST.find(note) {
        return read_summary(&note[..list.start()]);
    }
    let mut read = ReleaseNote::default();
    let text = without_markup(note);
    for line in without_bold(&text).lines() {
        let line = BULLET.replace(line.trim(), "");
        let line = NUMBER.replace(&line, "");
        let item = SPACE.replace_all(&line, " ").into_owned();
        let words = item.to_lowercase().replace(['*', '_', '`', '#'], "");
        let words = words.trim();
        if matches!(words, "new contributors" | "full changelog") {
            break;
        }
        let is_ignored = TITLE.is_match(&item)
            || matches!(words, "" | "what's changed" | "whats changed")
            || words.starts_with("compare: ")
            || words.contains("/compare/")
            || RANGE.is_match(words);
        if !is_ignored {
            read.total_items += 1;
            read.items.push(shortened(item));
        }
    }
    // The newest are last in the list.
    read.items.reverse();
    read.items.truncate(ITEMS_SHOWN);
    read
}

/// `normalizeDesktopUpdateReleaseNotes`: the notes of releases of one track, newest first.
pub fn normalized(raw: &[RawNote], offered: &str, track: Track, date: Option<&str>) -> Notes {
    let released_at = |version: &str| match date.filter(|_| version == offered) {
        Some(date) => Some(date.to_owned()),
        None => {
            let day = BUILD_DAY.captures(version)?;
            Some(format!("{}-{}-{}", &day[1], &day[2], &day[3]))
        }
    };
    let mut releases: Vec<ReleaseNote> = raw
        .iter()
        .filter(|raw| Track::of(&raw.version) == track)
        .map(|raw| ReleaseNote {
            version: raw.version.clone(),
            released_at: released_at(&raw.version),
            ..read(&raw.note)
        })
        .filter(|note| note.total_items > 0 || note.stats.is_some())
        .collect();
    let omitted = releases.len().saturating_sub(RELEASES_SHOWN);
    releases.truncate(RELEASES_SHOWN);
    Notes { releases, omitted }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(version: &str, note: &str, track: Track, date: Option<&str>) -> ReleaseNote {
        let raw = [RawNote {
            version: version.into(),
            note: note.into(),
        }];
        let mut notes = normalized(&raw, version, track, date);
        assert_eq!((notes.releases.len(), notes.omitted), (1, 0));
        notes.releases.remove(0)
    }

    #[test]
    fn the_newest_changes_come_first_and_all_are_counted() {
        let changes: Vec<String> = (1..=10).map(|at| format!("- fix: change {at}")).collect();
        let note = changes.join("\n")
            + "\n## New Contributors\n- @human made their first contribution in #1"
            + "\n**Full Changelog**: https://github.com/a/b/compare/old...new";
        let note = one("0.0.36-nightly.20260828.1213", &note, Track::Nightly, None);
        assert_eq!(note.released_at.as_deref(), Some("2026-08-28"));
        assert_eq!((note.items.len(), note.total_items), (8, 10));
        assert_eq!(note.items[0], "fix: change 10");
    }

    #[test]
    fn the_html_of_github_reads_like_its_markdown() {
        let html = "<h2>What's Changed</h2><ul><li>Older fix</li><li>Newer &amp; <b>better</b></li></ul>\
                    <h2>New Contributors</h2><ul><li>@human</li></ul><h2>Full Changelog</h2>";
        let note = one("1.2.3", html, Track::Stable, None);
        assert_eq!(note.items, ["Newer & better", "Older fix"]);
        assert_eq!(note.total_items, 2);
    }

    #[test]
    fn a_written_summary_leaves_out_the_folded_list() {
        let summary = "**v1.2.4** · 12 changes from 3 contributors\n## Highlights\n\
                       Link machines (beta).\n## Fixes\n- **Fast.** Fix 1 (#1, #2)\n- Fix 2 (#2)\n\
                       <details>\n<summary>Full changelog</summary>\n* fix: raw\n</details>";
        let date = "2026-10-29T10:00:00.000Z";
        let note = one("1.2.4", summary, Track::Stable, Some(date));
        assert_eq!(note.released_at.as_deref(), Some(date));
        assert_eq!(
            note.stats.as_deref(),
            Some("12 changes from 3 contributors")
        );
        assert_eq!(note.intro.as_deref(), Some("Link machines (beta)."));
        assert_eq!(note.items, ["**Fast.** Fix 1", "Fix 2"]);
        assert_eq!(note.total_items, 3);
    }
}
