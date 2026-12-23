//! What an approval asks to run, as it will run (`approvalTextParts`): characters a screen would
//! not draw are shown by name, and text too long to show in full as its beginning and its end.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

/// Bytes shown of a cut text, and the part of them its end takes.
const MOST: usize = 100_000;
const TAIL: usize = 4_000;
/// Runs of named characters shown in the beginning.
const MOST_NAMED: usize = 2_000;

// Control, format, separator and ignorable characters draw as nothing or as a blank box, and some
// reorder the text beside them. A line feed and a tab draw as themselves.
static UNDRAWN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\x00-\x08\x0B-\x1F\x7F-\x{9F}\p{Zl}\p{Zp}\p{Cf}\p{Default_Ignorable_Code_Point}]")
        .expect("a fixed pattern")
});
static PICTURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\p{Extended_Pictographic}&&\p{Emoji}]$").expect("fixed"));
static TONED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\p{Emoji_Modifier_Base}$").expect("fixed"));

/// Text with the ranges in it that name an undrawn character.
#[derive(Debug, Default, PartialEq)]
pub struct Part {
    pub text: String,
    pub named: Vec<Range<usize>>,
}

#[derive(Debug, PartialEq)]
pub struct Parts {
    pub head: Part,
    /// The end of a cut text, and how many characters between the two are left out.
    pub tail: Option<(Part, usize)>,
}

fn is_tone(c: char) -> bool {
    ('\u{1f3fb}'..='\u{1f3ff}').contains(&c)
}

fn is(pattern: &Regex, c: char) -> bool {
    pattern.is_match(c.encode_utf8(&mut [0; 4]))
}

fn is_picture(c: Option<char>) -> bool {
    c.is_some_and(|c| !is_tone(c) && is(&PICTURE, c))
}

/// Whether an undrawn character is part of an emoji: a joiner between two, or a presentation
/// selector after one or in a keycap.
fn is_in_emoji(text: &str, at: usize, c: char) -> bool {
    if !matches!(c, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}') {
        return false;
    }
    let mut before = text[..at].chars().rev();
    let last = before.next();
    let after = text[at + c.len_utf8()..].chars().next();
    if c != '\u{200d}' {
        let keycap = c == '\u{fe0f}'
            && last.is_some_and(|c| matches!(c, '0'..='9' | '#' | '*'))
            && after == Some('\u{20e3}');
        return is_picture(last) || keycap;
    }
    if !is_picture(after) {
        return false;
    }
    match last {
        Some('\u{fe0f}') => is_picture(before.next()),
        Some(tone) if is_tone(tone) => before.next().is_some_and(|c| is(&TONED, c)),
        last => is_picture(last),
    }
}

fn name(c: char) -> String {
    match c {
        '\r' => "\\r".into(),
        '\u{8}' => "\\b".into(),
        '\u{1b}' => "\\e".into(),
        c => format!("U+{:04X}", u32::from(c)),
    }
}

/// `text` with its undrawn characters named, up to `most` runs of them, and where it stopped.
fn scan(text: &str, most: usize) -> (Part, usize) {
    let mut part = Part::default();
    let (mut end, mut runs) = (0, 0);
    for found in UNDRAWN.find_iter(text) {
        let Some(c) = found.as_str().chars().next() else {
            continue;
        };
        if is_in_emoji(text, found.start(), c) {
            continue;
        }
        let joins = found.start() == end && runs > 0;
        if !joins {
            if runs == most {
                part.text.push_str(&text[end..found.start()]);
                return (part, found.start());
            }
            part.text.push_str(&text[end..found.start()]);
            part.named.push(part.text.len()..part.text.len());
            runs += 1;
        }
        part.text.push_str(&name(c));
        let length = part.text.len();
        if let Some(run) = part.named.last_mut() {
            run.end = length;
        }
        end = found.end();
    }
    part.text.push_str(&text[end..]);
    (part, text.len())
}

pub fn parts(text: &str) -> Parts {
    let cut = if text.len() > MOST {
        text.floor_char_boundary(MOST - TAIL)
    } else {
        text.len()
    };
    let (head, stop) = scan(&text[..cut], MOST_NAMED);
    if stop == text.len() {
        return Parts { head, tail: None };
    }
    let start = text.ceil_char_boundary(stop.max(text.len() - TAIL.min(text.len())));
    let (tail, _) = scan(&text[start..], usize::MAX);
    let hidden = text[stop..start].encode_utf16().count();
    Parts {
        head,
        tail: Some((tail, hidden)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_characters_are_named_and_emoji_stay_whole() {
        let shown = parts("rm a\u{202e}\u{200b}b\r\n\t\u{1b}[0m");
        assert_eq!(shown.head.text, "rm aU+202EU+200Bb\\r\n\t\\e[0m");
        assert_eq!(shown.head.named, [4..16, 17..19, 21..23]);
        for whole in ["👩🏽‍💻 ❤️ 1️⃣", "plain \u{e9}"] {
            assert_eq!(parts(whole).head.text, whole);
        }
        assert_eq!(parts("a\u{200d}b").head.text, "aU+200Db");
    }

    #[test]
    fn a_long_text_always_shows_its_end() {
        let text = format!("{}é; rm -rf /", "x".repeat(300_000));
        let shown = parts(&text);
        let (tail, hidden) = shown.tail.unwrap();
        assert!(tail.text.ends_with("é; rm -rf /"));
        let drawn = shown.head.text.chars().count() + tail.text.chars().count();
        assert_eq!(drawn + hidden, text.chars().count());
    }
}
