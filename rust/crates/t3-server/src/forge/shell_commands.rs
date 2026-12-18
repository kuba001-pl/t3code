//! The hosts' CLI commands T3 recognizes in an agent's shell (`sourceControlDefinitions.ts`):
//! `changeRequestCloseCommand`, `changeRequestCreateCommand` and `changeRequestsClosedBy`.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use fancy_regex::Regex;

/// Every definition's `changeRequestCloseCommand`, in registry order.
fn close_commands() -> &'static [regex::Regex] {
    static RES: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        [
            r"(?-u:\b)gh\s+(?:pr\s+(?:merge|close)|stack\s+merge)(?-u:\b)",
            r"(?-u:\b)origin\s+pr\s+(?:merge|close)(?-u:\b)",
            r"(?-u:\b)glab\s+mr\s+(?:merge|accept|close)(?-u:\b)",
            r"(?-u:\b)cafe\s+(?:pr|stack)\s+(?:merge|close)(?-u:\b)",
            r"(?-u:\b)src\s+pr\s+(?:merge|close)(?-u:\b)",
            r"(?-u:\b)(?:tea\s+(?:pr|pulls?)|(?:fj|gt)\s+pr)\s+(?:merge|m|close)(?-u:\b)",
            r#"(?-u:\b)az\s+repos\s+pr\s+update(?-u:\b)[^;&|]*--status[\s=]+["']?(?:completed|abandoned)(?-u:\b)"#,
        ]
        .iter()
        .map(|re| regex::Regex::new(re).expect("close command"))
        .collect()
    })
}

/// Every definition's `changeRequestCreateCommand`, in registry order.
fn create_commands() -> &'static [regex::Regex] {
    static RES: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    RES.get_or_init(|| {
        [
            r"(?-u:\b)gh\s+pr\s+(?:create|new)(?-u:\b)",
            r"(?-u:\b)glab\s+mr\s+(?:create|new)(?-u:\b)",
            r"(?-u:\b)src\s+pr\s+(?:create|new)(?-u:\b)",
        ]
        .iter()
        .map(|re| regex::Regex::new(re).expect("create command"))
        .collect()
    })
}

/// `isChangeRequestCloseCommand`: a host CLI command that merges or closes a change request.
pub fn is_close_command(command: &str) -> bool {
    close_commands()
        .iter()
        .any(|re| re.is_match(command))
}

/// A host CLI command that opens a change request (`changeRequestCreateCommand`).
pub fn is_create_command(command: &str) -> bool {
    create_commands()
        .iter()
        .any(|re| re.is_match(command))
}

fn shell_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#""((?:\\[\s\S]|[^"\\])*)"?|'([^']*)'?|((?:\\[\s\S]|[^\s"'\\])+(?:(?<==)(?:"(?:\\[\s\S]|[^"\\])*"|'[^']*'))?)"#,
        )
        .expect("shell word")
    })
}

fn named_change_request() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:--id=)?#?(\d+)$|^(?!-)\S*/(?:pulls?|merge_requests)/(\d+)/?$")
            .expect("named")
    })
}

fn shell_wrapper() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\S+ -l?c ((?:"(?:\\[\s\S]|[^"\\])*"|'[^']*')+)$"#).expect("wrapper")
    })
}

fn unescape_double(text: &str) -> String {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r#"\\([\\"$`])"#).expect("unescape"))
        .replace_all(text, "$1")
        .into_owned()
}

fn unquote_bare(text: &str) -> String {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r#"\\([\s\S])|["']"#).expect("unquote"))
        .replace_all(text, "$1")
        .into_owned()
}

/// What `changeRequestsClosedBy` names: `None` for "any".
pub type Named = Option<BTreeSet<u64>>;

/// `changeRequestsClosedBy`: the change request numbers a merge or close command names, or
/// `None` ("any") when one names none.
pub fn closed_by(input: &str) -> Named {
    let script = shell_wrapper()
        .captures(input)
        .ok()
        .flatten()
        .and_then(|c| c.get(1).map(|m| m.as_str().to_owned()));
    let command = match script {
        None => input.to_owned(),
        Some(script) => shell_word()
            .captures_iter(&script)
            .filter_map(Result::ok)
            .map(|c| {
                if let Some(double) = c.get(1) {
                    unescape_double(double.as_str())
                } else {
                    c.get(2).map_or(String::new(), |m| m.as_str().to_owned())
                }
            })
            .collect::<String>(),
    };
    let comment = Regex::new(r"^#(?!\d+$)").expect("comment");
    let mut named = BTreeSet::new();
    for close in close_commands() {
        for found in close.find_iter(&command) {
            let rest = &command[found.start()..];
            let args = rest.split([';', '&', '|', '\n']).next().unwrap_or_default();
            let mut target: Option<String> = None;
            let mut end: Option<usize> = None;
            for word in shell_word().captures_iter(args).filter_map(Result::ok) {
                let whole = word.get(0).expect("word");
                let continues = end == Some(whole.start());
                end = Some(whole.end());
                if continues {
                    continue;
                }
                if let Some(bare) = word.get(3)
                    && comment.is_match(bare.as_str()).unwrap_or(false)
                {
                    break;
                }
                let text = if let Some(double) = word.get(1) {
                    double.as_str().to_owned()
                } else if let Some(single) = word.get(2) {
                    single.as_str().to_owned()
                } else {
                    word.get(3)
                        .map_or(String::new(), |bare| unquote_bare(bare.as_str()))
                };
                if let Ok(Some(caps)) = named_change_request().captures(&text) {
                    target = caps
                        .get(1)
                        .or_else(|| caps.get(2))
                        .map(|m| m.as_str().to_owned());
                }
                if target.is_some() {
                    break;
                }
            }
            let number = target.as_deref().and_then(|t| t.parse::<u64>().ok())?;
            named.insert(number);
        }
    }
    (!named.is_empty()).then_some(named)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_pull_requests_a_command_merges() {
        assert!(is_close_command("gh pr merge 19 --squash"));
        assert!(!is_close_command("gh pr view 19"));
        assert_eq!(closed_by("gh pr merge 19 --squash"), Some(BTreeSet::from([19])));
        assert_eq!(closed_by("gh pr merge"), None);
        assert_eq!(
            closed_by("gh pr close https://github.com/a/b/pull/7"),
            Some(BTreeSet::from([7]))
        );
        assert_eq!(
            closed_by(r#"/bin/zsh -lc "gh pr merge 21 --body \"done\"""#),
            Some(BTreeSet::from([21]))
        );
        assert_eq!(closed_by("gh pr merge --subject \"Release 20\""), None);
        assert!(is_create_command("gh pr create --fill"));
    }
}
