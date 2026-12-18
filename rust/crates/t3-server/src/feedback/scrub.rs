//! `scrubFeedback.ts`: redacts secrets, emails, credential URLs, known private values and file
//! paths from agent feedback text, then caps it. JS `\b` and `\w` are ASCII here, so both are
//! spelled out as ASCII lookarounds.

use std::sync::LazyLock;

use fancy_regex::{Captures, Regex};

pub const FEEDBACK_TEXT_MAX_CHARS: usize = 300;
const REDACTED: &str = "[redacted]";

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid scrub pattern")
}

static TOKEN_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?<![A-Za-z0-9_])(?:sk-|sk_live_|pk_live_|rk_live_|gh[pousr]_|github_pat_|glpat-|xox[abprs]-|xapp-|npm_|hf_|AIza|AKIA|ASIA)[A-Za-z0-9_-]{8,}",
    )
});
static JWT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?<![A-Za-z0-9_])eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+"));
static CREDENTIAL_URL: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)(?<![A-Za-z0-9_])[a-z][a-z0-9+.-]*://[^\s/@]+@\S+"));
static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"[A-Za-z0-9.!#$%&'*+=?^_`{|}~-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}")
});

/// `pathStart(outside)`: `/a/`, `~/` or `~\`, `file://`, a drive, UNC, or a redacted prefix.
fn path_start(outside: &str) -> String {
    format!(r"(?:/[^{outside}/]*/|~[\\/]|file://|[A-Za-z]:[\\/]|\\\\|\[redacted\][\\/])")
}

static QUOTED_PATH: LazyLock<Regex> = LazyLock::new(|| {
    let alternatives: Vec<String> = ["\"", "'", "`"]
        .iter()
        .map(|quote| {
            format!(
                r"{quote}{}[^{quote}\n]*{quote}",
                path_start(&format!(r"{quote}\n"))
            )
        })
        .collect();
    regex(&alternatives.join("|"))
});

static PATH: LazyLock<Regex> = LazyLock::new(|| {
    let start = [
        r"\[redacted\](?=://|[\\/])(?:://)?",
        r#"(?<![A-Za-z0-9_.:/~-])/[^\s/\\"'`<>(){},;:|]+/(?=\S)"#,
        r"(?<![A-Za-z0-9_~-])~[\\/]",
        r"(?<![A-Za-z0-9_])file://",
        r"(?<![A-Za-z0-9_])[A-Za-z]:[\\/]",
        r"(?<![A-Za-z0-9_\\])\\\\[^\s\\/]+\\",
    ]
    .join("|");
    regex(&format!(r"(?:{start})[^\n]*"))
});

static LONG_RUN: LazyLock<Regex> = LazyLock::new(|| regex(r"(?:[A-Za-z0-9_+=-]|\[redacted\])+"));

fn entropy(value: &str) -> f64 {
    let mut counts = std::collections::HashMap::new();
    for c in value.chars() {
        *counts.entry(c).or_insert(0usize) += 1;
    }
    // `value.length` counts UTF-16 units; runs are ASCII.
    let length = value.encode_utf16().count() as f64;
    counts
        .values()
        .map(|&count| {
            let probability = count as f64 / length;
            -probability * probability.log2()
        })
        .sum()
}

/// Long identifiers such as tool names have few digits; keys, hashes and ids have many.
fn looks_random(value: &str) -> bool {
    value.chars().filter(char::is_ascii_digit).count() >= 2
        && value.chars().any(|c| c.is_ascii_alphabetic())
        && entropy(value) >= 3.5
}

fn spans(text: &str, pattern: &Regex) -> Vec<(usize, usize)> {
    pattern
        .find_iter(text)
        .filter_map(Result::ok)
        .map(|found| (found.start(), found.end()))
        .collect()
}

/// `redactAll`: replaces the union of every pattern's matches, so overlaps redact whole.
fn redact_all(text: &str, patterns: &[&Regex]) -> String {
    let mut found: Vec<(usize, usize)> = patterns
        .iter()
        .flat_map(|pattern| spans(text, pattern))
        .collect();
    found.sort_by_key(|(start, _)| *start);
    let mut result = String::new();
    let mut at = 0;
    for (start, end) in found {
        if start < at {
            at = at.max(end);
            continue;
        }
        result.push_str(&text[at..start]);
        result.push_str(REDACTED);
        at = end;
    }
    result.push_str(&text[at..]);
    result
}

fn known_patterns(sensitive: &[String]) -> Vec<Regex> {
    let mut seen = Vec::new();
    for value in sensitive {
        let value = value.trim();
        if value.chars().count() < 3 {
            continue;
        }
        for line in value.split('\n').map(str::trim).filter(|l| !l.is_empty()) {
            if !seen.iter().any(|known: &String| known == line) {
                seen.push(line.to_owned());
            }
        }
    }
    seen.iter()
        .map(|value| {
            regex(&format!(
                "(?<![A-Za-z0-9_]){}(?![A-Za-z0-9_])",
                fancy_regex::escape(value)
            ))
        })
        .collect()
}

/// `scrubFeedbackText`: the scrubbed text capped at `max_chars` characters, and whether any of
/// it was dropped to fit.
pub fn scrub_text(text: &str, sensitive: &[String], max_chars: usize) -> (String, bool) {
    // Bounds the scrubbing cost; the margin keeps a secret that crosses the cap whole.
    let window = max_chars * 4;
    let mut chars = text.chars();
    let mut scrubbed: String = chars.by_ref().take(window).collect();
    let next = chars.next();
    // Only a match in the line the window cut can reach past it, so none of that line is kept.
    if next.is_some_and(|c| c != '\n') {
        let keep = scrubbed.rfind('\n').map_or(0, |index| index + 1);
        scrubbed.truncate(keep);
        scrubbed.push_str(REDACTED);
    }
    let known = known_patterns(sensitive);
    let mut patterns: Vec<&Regex> = vec![&CREDENTIAL_URL, &TOKEN_PREFIX, &JWT, &EMAIL];
    patterns.extend(known.iter());
    let scrubbed = redact_all(&scrubbed, &patterns);
    let scrubbed = QUOTED_PATH.replace_all(&scrubbed, |captures: &Captures| {
        let quote = captures[0].chars().next().unwrap_or('"');
        format!("{quote}{REDACTED}{quote}")
    });
    let scrubbed = PATH.replace_all(&scrubbed, REDACTED);
    let scrubbed = LONG_RUN.replace_all(&scrubbed, |captures: &Captures| {
        let run = &captures[0];
        if run.encode_utf16().count() >= 32 && (run.contains(REDACTED) || looks_random(run)) {
            REDACTED.to_owned()
        } else {
            run.to_owned()
        }
    });
    let total = scrubbed.chars().count();
    (
        scrubbed.chars().take(max_chars).collect(),
        next.is_some() || total > max_chars,
    )
}

pub fn scrub(text: &str, sensitive: &[String]) -> String {
    scrub_text(text, sensitive, FEEDBACK_TEXT_MAX_CHARS).0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Outputs of Node's `scrubFeedbackText` for the same inputs.
    #[test]
    fn matches_node_scrubbing() {
        let sensitive: Vec<String> = ["thread-xyz", "ab", "/home/kuba001", "multi\nline value"]
            .map(str::to_owned)
            .to_vec();
        let cases = [
            (
                "token sk-abcdefgh1234 in /home/me/my proj/x.rs, mail a.b@c.io, see \"~/x y\" for thread-xyz; ab and 3/10 and/or /compact https://u:p@h.io/x",
                "token [redacted] in [redacted]",
            ),
            (
                "mail a.b@c.io and \"~/x y\" for thread-xyz; ab, 3/10 and/or /compact",
                "mail [redacted] and \"[redacted]\" for [redacted]; ab, 3/10 and/or /compact",
            ),
            ("Xa9Kq2Lm8Zt4Rb7Nc1Vd5Hf3Jg6Pw0Ys", "[redacted]"),
            (
                "t3_thread_read_and_some_other_long_name",
                "t3_thread_read_and_some_other_long_name",
            ),
            ("C:\\Users\\me\\file.txt then more", "[redacted]"),
            (
                "see \\\\server\\share\\x and file:///etc/hosts",
                "see [redacted]",
            ),
            (
                "jwt eyJhbGciOi.eyJzdWIiOi.SflKxwRJSM here",
                "jwt [redacted] here",
            ),
            (
                "`/usr/local/bin/x y` and '/tmp/a b' ok",
                "`[redacted]` and '[redacted]' ok",
            ),
            (
                "the /mcp /compact command, ~/notes and a~/b",
                "the /mcp /compact command, [redacted]",
            ),
            (
                "ghp_abcdefghijklmnop then line\nsecond line with line value inside",
                "[redacted] then line\nsecond line with [redacted] inside",
            ),
            (
                "[redacted]/foo and abc[redacted]def1234567890abcdefghijklmnop",
                "[redacted]",
            ),
            ("/home/kuba001/project is mine", "[redacted]"),
            ("a@b.co,c@d.org", "[redacted],[redacted]"),
            (
                "ok — unicode ✓ path /α/β/γ end",
                "ok — unicode ✓ path [redacted]",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                scrub_text(input, &sensitive, 300),
                (expected.to_owned(), false),
                "{input}"
            );
        }
        assert_eq!(
            scrub_text(&"é".repeat(400), &sensitive, 300),
            ("é".repeat(300), true)
        );
        let cut_line = format!("{}\n{}", "x".repeat(1199), "y".repeat(10));
        assert_eq!(
            scrub_text(&cut_line, &sensitive, 300),
            ("x".repeat(300), true)
        );
        assert_eq!(
            scrub_text(&"x".repeat(1205), &sensitive, 300),
            (REDACTED.to_owned(), true)
        );
    }
}
