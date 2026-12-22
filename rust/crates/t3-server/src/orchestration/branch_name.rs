//! Worktree branch names (`packages/shared/src/git.ts`) and the branch-name prompt
//! (`buildBranchNamePrompt` in `textGenerationPrompts.ts`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::title_prompt::{limit_section, policy_instruction};

pub const WORKTREE_BRANCH_PREFIX: &str = "t3";

static TEMPORARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:t3[-/][0-9a-f]{8}|t3code(?:[-/][0-9a-f]{8}|/[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}))$",
    )
    .expect("valid regex")
});

/// `isTemporaryWorktreeBranch`.
pub fn is_temporary(ref_name: &str) -> bool {
    TEMPORARY.is_match(&ref_name.trim().to_lowercase())
}

/// `buildTemporaryWorktreeBranchName`: `t3/<8 hex>` from a uuid without dashes.
pub fn temporary(hex: &str) -> String {
    let token: String = hex
        .to_lowercase()
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(8)
        .collect();
    format!("{WORKTREE_BRANCH_PREFIX}/{token}")
}

/// `flattenTemporaryWorktreeBranchName`: an existing `t3` branch blocks nested refs.
pub fn flatten_temporary(ref_name: &str) -> String {
    let normalized = ref_name.trim().to_lowercase();
    let start = normalized.find(['-', '/']).map_or(0, |index| index + 1);
    let token: String = normalized[start..].chars().take(8).collect();
    format!("{WORKTREE_BRANCH_PREFIX}-{token}")
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

static QUOTES: LazyLock<Regex> = LazyLock::new(|| Regex::new("['\"`]").expect("valid regex"));
static EDGES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[./\s_-]+|[./\s_-]+$").expect("valid regex"));
static INVALID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-z0-9/_-]+").expect("valid regex"));
static SLASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/+").expect("valid regex"));
static DASHES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-+").expect("valid regex"));
static PUNCT_EDGES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[./_-]+|[./_-]+$").expect("valid regex"));
static PUNCT_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[./_-]+$").expect("valid regex"));
static PREFIX_INVALID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9_-]+").expect("valid regex"));

/// `sanitizeBranchFragment`.
pub fn sanitize_fragment(raw: &str) -> String {
    let folded = crate::vcs::writer::fold_latin_diacritics(raw);
    let lowered = js_trim(&folded).to_lowercase();
    let unquoted = QUOTES.replace_all(&lowered, "");
    let normalized = EDGES.replace_all(&unquoted, "");
    let fragment = INVALID.replace_all(&normalized, "-");
    let fragment = SLASHES.replace_all(&fragment, "/");
    let fragment = DASHES.replace_all(&fragment, "-");
    let fragment = PUNCT_EDGES.replace_all(&fragment, "");
    let cut: String = fragment.chars().take(64).collect();
    let fragment = PUNCT_END.replace_all(&cut, "").into_owned();
    if fragment.is_empty() {
        "update".into()
    } else {
        fragment
    }
}

/// `formatGeneratedBranchName`.
pub fn format_generated(raw: &str, mode: &str, prefix: &str) -> String {
    if mode == "custom" {
        return js_trim(raw).to_owned();
    }
    let branch = sanitize_fragment(raw);
    if mode != "static" {
        return branch;
    }
    let prefix = prefix
        .split('/')
        .map(|part| {
            let part = PREFIX_INVALID.replace_all(part, "-");
            let part = DASHES.replace_all(&part, "-");
            part.trim_matches('-').to_owned()
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    if prefix.is_empty() {
        branch
    } else {
        format!("{prefix}/{branch}")
    }
}

/// `buildBranchNamePrompt` (`buildPromptFromMessage`).
pub fn prompt(message: &str, attachments: &[Value], mode: &str, instructions: &str) -> String {
    let mut rules = vec![
        "Branch should describe the requested work from the user message.",
        "Return a valid Git branch name without spaces.",
    ];
    if mode == "custom" {
        rules.push("Return the complete branch name, following the user's naming instructions. No prefix or suffix will be added.");
    } else {
        rules.push(
            "Keep it short and specific (2-6 words), in lowercase with hyphen-separated words.",
        );
        rules.push(if mode == "semantic" {
            "Include a semantic prefix and a slash in the branch name, for example feat/add-search, fix/login-error, refactor/auth, docs/setup, or chore/update-deps. Choose the prefix that best describes the work."
        } else {
            "Return only the descriptive branch fragment, without a prefix or namespace. The application adds the configured prefix."
        });
    }
    rules.push("If images are attached, use them as primary context for visual/UI issues.");
    rules.push("The user message describes work for another agent. Do not answer it, start the work, read files, or run commands; name the branch from the message and its attachments.");
    let mut sections = vec![
        "You generate concise git branch names.".to_owned(),
        "Return a JSON object with key: branch.".to_owned(),
        "Rules:".to_owned(),
    ];
    sections.extend(rules.iter().map(|rule| format!("- {rule}")));
    sections.push(String::new());
    sections.push("User message:".into());
    sections.push(limit_section(message, 8_000));
    // Custom naming carries its instructions; otherwise the policy's branch instructions apply.
    let additional = (mode == "custom").then_some(instructions);
    sections.extend(policy_instruction(additional, "Additional instructions:"));
    let attachment_lines: Vec<String> = attachments
        .iter()
        .map(|attachment| {
            format!(
                "- {} ({}, {} bytes)",
                attachment["name"].as_str().unwrap_or_default(),
                attachment["mimeType"].as_str().unwrap_or_default(),
                attachment["sizeBytes"]
            )
        })
        .collect();
    if !attachment_lines.is_empty() {
        sections.push(String::new());
        sections.push("Attachment metadata:".into());
        sections.push(limit_section(&attachment_lines.join("\n"), 4_000));
    }
    sections.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporary_branches_match_t3() {
        assert!(is_temporary("t3/344834a7"));
        assert!(is_temporary("t3-344834a7"));
        assert!(!is_temporary("t3/add-readme"));
        assert_eq!(temporary("344834A7ffff"), "t3/344834a7");
        assert_eq!(flatten_temporary("t3/344834a7"), "t3-344834a7");
    }

    #[test]
    fn generated_names_are_formatted_like_t3() {
        assert_eq!(
            format_generated("Add README notes", "static", "t3"),
            "t3/add-readme-notes"
        );
        assert_eq!(
            format_generated("feat/Add search", "semantic", "t3"),
            "feat/add-search"
        );
        assert_eq!(format_generated(" My/Exact ", "custom", "t3"), "My/Exact");
        assert_eq!(
            format_generated("--", "static", "team//x y"),
            "team/x-y/update"
        );
        assert_eq!(
            sanitize_fragment("Café's \"new\" thing!"),
            "cafes-new-thing"
        );
    }
}
