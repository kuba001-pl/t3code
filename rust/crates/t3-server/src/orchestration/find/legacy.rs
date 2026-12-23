//! Messages from before context had records of its own, which held it as text blocks
//! (`packages/shared/src/composerContextLegacy.ts`). Find hides context chips, so each block
//! becomes a chip without its label.

use std::sync::LazyLock;

use fancy_regex::Regex;

fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

static TRAILING_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"\n*<(terminal_context|element_context|preview_annotation)>\n((?:(?!\n</\1>)[\s\S])*)\n</\1>\s*\z",
    )
});
static REVIEW: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?m)^<(terminal_context|element_context|preview_annotation)>\n[\s\S]*?\n</\1>|<review_comment\b(?=[^>]*filePath="[^"]+")(?=[^>]*sectionId="[^"]+")(?=[^>]*startIndex="\d+")(?=[^>]*endIndex="\d+")[^>]*>(?:(?!</review_comment>|^`{3,})[\s\S]|^(`{3,})[^\n]*\n[\s\S]*?^\2`*[ \t]*$)*</review_comment>"#,
    )
});
static TERMINAL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(.*?) (?:line (\d+)|lines (\d+)-(\d+))$"));

const CHIP: &str = "[context](t3-context://v1/legacy/context)";
const PLACEHOLDER: char = '\u{fffc}';

/// The headers of a block's `- header:` entries, or none when it is not made of entries.
fn entries(block: &str) -> Option<Vec<&str>> {
    let mut headers = Vec::new();
    for line in block.split('\n') {
        match line
            .strip_prefix("- ")
            .and_then(|line| line.strip_suffix(':'))
        {
            Some(header) if !header.is_empty() => headers.push(header),
            _ if !headers.is_empty() && line.starts_with("  ") => {}
            _ if line.trim().is_empty() => {}
            _ => return None,
        }
    }
    (!headers.is_empty()).then_some(headers)
}

/// The inline form of a terminal selection, as `@build:3-7`.
fn terminal_label(header: &str) -> Option<String> {
    let parts = TERMINAL.captures(header).ok()??;
    let part = |group: usize| parts.get(group).map(|part| part.as_str());
    let name = part(1)?.trim().to_lowercase();
    let slug = name.split_whitespace().collect::<Vec<_>>().join("-");
    if slug.is_empty() {
        return None;
    }
    Some(match (part(2), part(3), part(4)) {
        (Some(line), _, _) => format!("@{slug}:{line}"),
        (_, Some(from), Some(to)) if from == to => format!("@{slug}:{from}"),
        (_, Some(from), Some(to)) => format!("@{slug}:{from}-{to}"),
        _ => return None,
    })
}

/// Where `label` stands on its own in `body`.
fn find_label(body: &str, label: &str) -> Option<usize> {
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    body.match_indices(label).map(|(at, _)| at).find(|at| {
        let before = body[..*at].chars().next_back();
        let after = &body[at + label.len()..];
        let word = after.trim_start_matches(['.', '@']);
        !before.is_some_and(|c| is_word(c) || matches!(c, '@' | '.')) && !word.starts_with(is_word)
    })
}

/// `upgradeLegacyContextMessage`, or none when nothing changes.
pub fn upgrade(text: &str) -> Option<String> {
    let has_blocks = [
        "<terminal_context",
        "<element_context",
        "<preview_annotation",
        "<review_comment",
    ]
    .iter()
    .any(|marker| text.contains(marker));
    if !has_blocks && !text.contains(PLACEHOLDER) {
        return None;
    }
    let mut body = String::with_capacity(text.len());
    let mut done = 0;
    for block in REVIEW.find_iter(text).flatten() {
        if block.as_str().starts_with("<review_comment") {
            body.push_str(&text[done..block.start()]);
            body.push_str(CHIP);
            done = block.end();
        }
    }
    body.push_str(&text[done..]);
    // Reviews were appended last, so the blocks before them are looked for behind them.
    let without_chips = {
        let mut rest = body.trim_end();
        while let Some(shorter) = rest.strip_suffix(CHIP) {
            rest = shorter.trim_end();
        }
        rest.len()
    };
    let mut appended = 0;
    if without_chips < body.trim_end().len()
        && TRAILING_BLOCK
            .is_match(&body[..without_chips])
            .unwrap_or(false)
    {
        body.truncate(without_chips);
        appended += 1;
    }
    let mut terminals = Vec::new();
    while let Ok(Some(block)) = TRAILING_BLOCK.captures(&body) {
        let content = block.get(2).map_or("", |content| content.as_str());
        match block.get(1).map(|tag| tag.as_str()) {
            Some("terminal_context") => {
                let labels: Option<Vec<String>> =
                    entries(content)?.into_iter().map(terminal_label).collect();
                terminals.splice(0..0, labels?);
            }
            Some("element_context") => {
                let is_element =
                    |header: &str| header.starts_with('<') && header[1..].contains('>');
                if !entries(content)?.into_iter().all(is_element) {
                    return None;
                }
                appended += 1;
            }
            _ => appended += 1,
        }
        let start = block.get(0).map_or(0, |whole| whole.start());
        body.truncate(body[..start].trim_end_matches('\n').len());
    }
    let mut placed = 0;
    let mut upgraded = String::with_capacity(body.len());
    for character in body.chars() {
        if character == PLACEHOLDER {
            if placed < terminals.len() {
                upgraded.push_str(CHIP);
            }
            placed += 1;
        } else {
            upgraded.push(character);
        }
    }
    for label in terminals.iter().skip(placed) {
        match find_label(&upgraded, label) {
            Some(at) => upgraded.replace_range(at..at + label.len(), CHIP),
            None => appended += 1,
        }
    }
    upgraded.truncate(upgraded.trim_end().len());
    if appended > 0 {
        upgraded.push_str("\n\n");
        upgraded.push_str(CHIP);
    }
    Some(upgraded)
}
