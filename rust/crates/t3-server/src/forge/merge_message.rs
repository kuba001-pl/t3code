//! `removeAgentCredits`: an agent's co-author trailers and "Generated with" footer out of a merge
//! message. Code blocks and people's own trailers stay as written.

use std::sync::LazyLock;

use regex::Regex;

use crate::orchestration::title_prompt::js_trim;

const AGENT_EMAILS: [&str; 7] = [
    "noreply@anthropic.com",
    "claude@anthropic.com",
    "noreply@openai.com",
    "codex@openai.com",
    "cursoragent@cursor.com",
    "copilot@github.com",
    "noreply@github.com",
];

const CO_AUTHOR_PREFIX: &str = "co-authored-by:";

/// JavaScript's `\s`, for use inside a character class.
const SPACE: &str = r"\t\n\x0B\x0C\r\p{Z}\x{FEFF}";

fn compiled(pattern: &str) -> Regex {
    Regex::new(&pattern.replace("SPACE", SPACE)).expect("static pattern")
}

/// GitHub writes Copilot's trailer with its bot account's numbered noreply address.
static COPILOT_BOT_EMAIL: LazyLock<Regex> =
    LazyLock::new(|| compiled(r"^[0-9]+\+copilot@users\.noreply\.github\.com$"));
static GENERATED_BY_AGENT: LazyLock<Regex> = LazyLock::new(|| {
    compiled(
        r"^(?:🤖[SPACE]*)?(?i-u:generated (?:with|by))[SPACE]+(?i-u:claude(?: code)?|codex|cursor|github copilot|copilot|opencode|grok|antigravity)[.!]?$",
    )
});
static AGENT_LINK: LazyLock<Regex> = LazyLock::new(|| {
    compiled(
        r"\[([^\[\]\r\n]+)\]\((?i-u:https://(?:claude\.ai|claude\.com|www\.anthropic\.com|chatgpt\.com|openai\.com|cursor\.com|github\.com|opencode\.ai|x\.ai|antigravity\.google))(?:/[^SPACE)\[\]]*)?\)",
    )
});
static LIST_MARKER: LazyLock<Regex> = LazyLock::new(|| compiled(r"^[-*][SPACE]+"));
static FENCE: LazyLock<Regex> = LazyLock::new(|| compiled(r"^ {0,3}(`{3,}|~{3,})([^\r\n]*)$"));

fn is_agent_author(text: &str) -> bool {
    if !text
        .get(..CO_AUTHOR_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(CO_AUTHOR_PREFIX))
    {
        return false;
    }
    let Some((name, email)) = text[CO_AUTHOR_PREFIX.len()..]
        .strip_suffix('>')
        .and_then(|author| author.rsplit_once('<'))
    else {
        return false;
    };
    let email = email.to_lowercase();
    if COPILOT_BOT_EMAIL.is_match(&email) {
        return true;
    }
    // People use GitHub's generic noreply address too, so it also takes Copilot's name.
    AGENT_EMAILS.contains(&email.as_str())
        && (email != "noreply@github.com"
            || ["copilot", "github copilot"]
                .iter()
                .any(|copilot| js_trim(name).eq_ignore_ascii_case(copilot)))
}

fn is_credit(line: &str) -> bool {
    let text = LIST_MARKER.replace(js_trim(line), "");
    is_agent_author(&text) || GENERATED_BY_AGENT.is_match(&AGENT_LINK.replace_all(&text, "$1"))
}

fn without_newline(line: &str) -> &str {
    line.strip_suffix('\n')
        .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line))
}

pub fn remove_agent_credits(message: &str) -> String {
    let mut fence: Option<&str> = None;
    let mut removed = false;
    let mut kept: Vec<&str> = Vec::new();
    for raw in message.split_inclusive('\n') {
        let line = without_newline(raw);
        let mut credit = false;
        if line.starts_with("    ") || line.starts_with('\t') {
        } else if let Some(delimiter) = FENCE.captures(line) {
            let (_, [marker, rest]) = delimiter.extract();
            match fence {
                None if marker.starts_with('~') || !rest.contains('`') => fence = Some(marker),
                Some(open)
                    if marker.as_bytes()[0] == open.as_bytes()[0]
                        && marker.len() >= open.len()
                        && rest.trim_matches([' ', '\t']).is_empty() =>
                {
                    fence = None;
                }
                _ => {}
            }
        } else if fence.is_none() {
            credit = is_credit(line);
        }
        if credit {
            removed = true;
        } else {
            kept.push(raw);
        }
    }
    if !removed {
        return message.to_owned();
    }
    while kept.len() > 1
        && kept
            .last()
            .is_some_and(|line| without_newline(line).trim_matches([' ', '\t']).is_empty())
    {
        kept.pop();
    }
    without_newline(&kept.concat()).to_owned()
}
