//! Text a page chose, as it may reach tool results, statuses and logs: cut to size, without
//! `data:` payloads and without the values of password fields.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::mcp_oauth::utf16_prefix;

pub const MASKED_VALUE: &str = "••••••••";
const TITLE_MAX: usize = 512;

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("valid pattern")
}

pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// `text.slice(0, limit)`.
pub fn prefix(text: &str, limit: usize) -> String {
    utf16_prefix(text, limit).to_owned()
}

/// Cuts between grapheme clusters, so half a flag or joined emoji never draws as another one.
pub fn cut_text(text: &str, limit: usize) -> &str {
    if utf16_len(text) <= limit {
        return text;
    }
    let mut kept = 0;
    let mut end = 0;
    for (start, cluster) in text.grapheme_indices(true) {
        kept += utf16_len(cluster);
        if kept > limit {
            break;
        }
        end = start + cluster.len();
    }
    &text[..end]
}

fn is_regional(c: char) -> bool {
    ('\u{1F1E6}'..='\u{1F1FF}').contains(&c)
}

/// `truncatePreviewTitle`
pub fn truncate_title(title: &str) -> &str {
    let cut = utf16_prefix(title, TITLE_MAX);
    let run = cut.chars().rev().take_while(|c| is_regional(*c)).count();
    let splits_flag = run % 2 == 1 && title[cut.len()..].chars().next().is_some_and(is_regional);
    if splits_flag {
        &cut[..cut.len() - '\u{1F1E6}'.len_utf8()]
    } else {
        cut
    }
}

/// A `data:` address carries its content, which can be a whole file. Only its media type stays:
/// the payload can hold any character and parameters are chosen by the page too.
pub fn without_data_payload(url: &str) -> Cow<'_, str> {
    static ESCAPE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?i)\\(x[\da-f]{2}|u[\da-f]{4}|[^\n\r\u{2028}\u{2029}])"));
    static DATA: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^data:([^,;]*)"));
    static MEDIA_TYPE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"^[A-Za-z0-9_.+-]{1,64}/[A-Za-z0-9_.+-]{1,64}$"));
    // The scheme is read as a browser would, through the quotes and escapes of a YAML value.
    let unquoted = url.strip_prefix(['"', '\'']).unwrap_or(url);
    let decoded = ESCAPE.replace_all(unquoted, |found: &Captures<'_>| {
        let code = &found[1];
        if code.len() > 1 && code.is_ascii() {
            return u32::from_str_radix(&code[1..], 16)
                .ok()
                .and_then(char::from_u32)
                .unwrap_or('\u{1}')
                .to_string();
        }
        match code {
            "t" => '\t',
            "n" => '\n',
            "r" => '\r',
            "\"" => '"',
            "\\" => '\\',
            _ => '\u{1}',
        }
        .to_string()
    });
    let read: String = decoded
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let read = read.trim_start_matches(|c: char| c <= ' ');
    let Some(data) = DATA.captures(read) else {
        return Cow::Borrowed(url);
    };
    let named = crate::mcp_oauth::js_trim(&data[1]);
    let media = if MEDIA_TYPE.is_match(named) {
        named
    } else {
        ""
    };
    Cow::Owned(format!("data:{media},…"))
}

/// An address as statuses report it.
pub fn reported_url(url: &str) -> String {
    prefix(&without_data_payload(url), 2048)
}

/// Chromium's own messages quote `data:` addresses whole; what a page logs is its own text.
pub fn console_text(text: &str, from_page: bool) -> Cow<'_, str> {
    static DATA: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)data:[^,;]*[,;]"));
    if from_page {
        return Cow::Borrowed(text);
    }
    let start = DATA.find_iter(text).map(|found| found.start()).find(|at| {
        !text[..*at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric())
    });
    match start {
        Some(at) => Cow::Owned(format!(
            "{}{}",
            &text[..at],
            without_data_payload(&text[at..])
        )),
        None => Cow::Borrowed(text),
    }
}

pub fn without_tree_payloads(tree: &str) -> String {
    static URL: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\s*- /url: "));
    let lines: Vec<String> = tree
        .split('\n')
        .map(|line| match URL.find(line) {
            Some(label) => format!(
                "{}{}",
                label.as_str(),
                without_data_payload(&line[label.end()..])
            ),
            None => line.to_owned(),
        })
        .collect();
    lines.join("\n")
}

/// The ways hidden values can be written in a snapshot.
pub struct Hidden(Vec<(String, bool)>);

fn json_escaped(text: &str) -> String {
    let quoted = serde_json::Value::from(text).to_string();
    quoted[1..quoted.len() - 1].to_owned()
}

impl Hidden {
    pub fn new(values: &[String]) -> Option<Self> {
        let mut forms: Vec<(String, bool)> = Vec::new();
        for value in values {
            // Playwright writes control characters like JSON does, with \xNN for the unnamed ones.
            let mut quoted = String::new();
            for c in value.chars() {
                match c {
                    '\\' | '"' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => {
                        quoted.push_str(&json_escaped(c.encode_utf8(&mut [0; 4])));
                    }
                    c if c.is_control() => quoted.push_str(&format!("\\x{:02x}", u32::from(c))),
                    c => quoted.push(c),
                }
            }
            // Short values need word boundaries, or they would hide unrelated text.
            let word = utf16_len(value) < 4;
            for form in [value.clone(), json_escaped(value), quoted] {
                for form in [form.replace('\'', "''"), form] {
                    if !form.is_empty() && !forms.contains(&(form.clone(), word)) {
                        forms.push((form, word));
                    }
                }
            }
        }
        // Longest first, so a form inside another never leaves the rest showing.
        forms.sort_by_key(|(form, _)| std::cmp::Reverse(utf16_len(form)));
        (!forms.is_empty()).then_some(Self(forms))
    }

    fn at(&self, text: &str, start: usize) -> Option<usize> {
        let in_word = |c: char| c == '_' || c.is_alphanumeric();
        self.0.iter().find_map(|(form, word)| {
            if !text[start..].starts_with(form.as_str()) {
                return None;
            }
            let end = start + form.len();
            let alone = !word
                || !(text[..start].chars().next_back().is_some_and(in_word)
                    || text[end..].chars().next().is_some_and(in_word));
            alone.then_some(end)
        })
    }

    /// Hides every value, except where `kept` says a match is not the page's text.
    fn replace(&self, text: &str, kept: impl Fn(usize, usize) -> bool) -> String {
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        while let Some(c) = text[at..].chars().next() {
            if let Some(end) = self.at(text, at) {
                if kept(at, end) {
                    out.push_str(&text[at..end]);
                } else {
                    out.push_str(MASKED_VALUE);
                }
                at = end;
            } else {
                out.push(c);
                at += c.len_utf8();
            }
        }
        out
    }

    pub fn mask(&self, text: &str) -> String {
        self.replace(text, |_, _| false)
    }

    /// Hides values in an accessibility tree and keeps roles and attributes, so refs work.
    pub fn mask_tree(&self, tree: &str) -> String {
        // Only Playwright's own attributes count, so a name cannot pretend to hold some.
        static LINE: LazyLock<Regex> = LazyLock::new(|| {
            pattern(concat!(
                r#"^(\s*- '?[^\s"':]+)( "(?:[^"\\]|\\[^\n\r\x{2028}\x{2029}])*"| /(?:[^\n\r\x{2028}\x{2029}]*?/)?)?"#,
                r"((?: \[(?:active|checked(?:=mixed)?|disabled|expanded|level=[0-9]+|pressed(?:=mixed)?|selected|",
                r"ref=(?:f[0-9]+)?e[0-9]+|cursor=pointer|box=-?[0-9]+,-?[0-9]+,[0-9]+,[0-9]+)\])*'?)",
                r"(:[^\n\r\x{2028}\x{2029}]*)?$",
            ))
        });
        let lines: Vec<String> = tree
            .split('\n')
            .map(|line| {
                let node = LINE.captures(line);
                let length = |group: usize| {
                    node.as_ref()
                        .and_then(|node| node.get(group))
                        .map_or(0, |part| part.len())
                };
                let name = length(1);
                let attributes = name + length(2);
                let end = attributes + length(3);
                self.replace(line, |from, to| {
                    to <= name || (from >= attributes && to <= end)
                })
            })
            .collect();
        lines.join("\n")
    }
}

/// `parseNetError`
pub fn net_error(text: &str) -> (i64, String) {
    static NAME: LazyLock<Regex> = LazyLock::new(|| pattern(r"ERR_[A-Z\d_]+"));
    let description = NAME
        .find(text)
        .map_or(text, |found| found.as_str())
        .to_owned();
    let code = match description.as_str() {
        "ERR_TIMED_OUT" => -7,
        "ERR_CONNECTION_CLOSED" => -100,
        "ERR_CONNECTION_RESET" => -101,
        "ERR_CONNECTION_REFUSED" => -102,
        "ERR_NAME_NOT_RESOLVED" => -105,
        "ERR_INTERNET_DISCONNECTED" => -106,
        "ERR_ADDRESS_UNREACHABLE" => -109,
        "ERR_CERT_AUTHORITY_INVALID" => -202,
        "ERR_EMPTY_RESPONSE" => -324,
        _ => -2,
    };
    (code, description)
}

/// `appLinkUrl`: whether an address names an app the system opens instead of a page.
pub fn is_app_link(raw: &str) -> bool {
    const BROWSER: [&str; 11] = [
        "about",
        "blob",
        "chrome",
        "data",
        "devtools",
        "file",
        "filesystem",
        "http",
        "https",
        "javascript",
        "view-source",
    ];
    url::Url::parse(raw).is_ok_and(|url| !BROWSER.contains(&url.scheme()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_addresses_keep_only_a_plain_media_type() {
        for (given, shown) in [
            ("https://example.com/data:x", "https://example.com/data:x"),
            ("data:text/html,<p>secret", "data:text/html,…"),
            (" DaTa:text/plain;x=y;base64,c2VjcmV0", "data:text/plain,…"),
            ("da\tta:se cret,x", "data:,…"),
            ("\"\\x64ata:image/png;base64,AAAA\"", "data:image/png,…"),
        ] {
            assert_eq!(without_data_payload(given), shown, "{given}");
        }
        assert_eq!(
            console_text("Not allowed to load data:text/html,secret now", false),
            "Not allowed to load data:text/html,…"
        );
        assert_eq!(console_text("metadata:a,b", false), "metadata:a,b");
        assert_eq!(
            console_text("data:text/html,mine", true),
            "data:text/html,mine"
        );
    }

    #[test]
    fn hidden_values_leave_the_tree_but_roles_and_refs_stay() {
        let hidden = Hidden::new(&["button".into(), "e4".into(), "a\"b\u{1}".into()]).unwrap();
        let tree =
            "- button \"button e4 e42\" [ref=e4] [cursor=pointer]: button\n  - text: a\\\"b\\x01";
        assert_eq!(
            hidden.mask_tree(tree),
            format!(
                "- button \"{MASKED_VALUE} {MASKED_VALUE} e42\" [ref=e4] [cursor=pointer]: {MASKED_VALUE}\n  - text: {MASKED_VALUE}"
            )
        );
        assert!(Hidden::new(&[]).is_none());
    }

    #[test]
    fn cuts_never_split_a_character_the_page_shows() {
        let family = "👨‍👩‍👧";
        assert_eq!(cut_text(&format!("ab{family}"), 6), "ab");
        let flags = format!("{}{}", "a".repeat(510), "🇵🇱");
        assert_eq!(truncate_title(&flags), "a".repeat(510));
    }
}
