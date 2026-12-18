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

// Where a shell starts a command, past `NAME=value` assignments and wrappers like `timeout 60`.
// A create command anywhere else, as in `echo "gh pr create"`, is text, not a command that runs.
const COMMAND_START: &str =
    r"(?:^|[;&|({`\n]|\b(?:do|then|else)\s)\s*(?:(?:\w+=\S*|env|time|nohup|timeout\s+\S+)\s+)*";

/// `CREATE_COMMANDS`: each create command where a shell starts one, with its host's kind.
fn create_runs() -> &'static [(&'static str, Regex)] {
    static RES: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    RES.get_or_init(|| {
        [
            ("gitlab", r"\bglab\s+mr\s+(?:create|new)\b"),
            ("github", r"\bgh\s+pr\s+(?:create|new)\b"),
            ("tanstack-source", r"\bsrc\s+pr\s+(?:create|new)\b"),
        ]
        .iter()
        .map(|(kind, command)| {
            // The subcommand must end its shell word: `gh pr create#x` runs another one.
            let run = format!(r"{COMMAND_START}{command}(?=$|[\s;&|)])");
            (*kind, Regex::new(&run).expect("create run"))
        })
        .collect()
    })
}

fn create_command_count(code: &str) -> usize {
    create_runs()
        .iter()
        .map(|(_, run)| run.find_iter(code).filter(Result::is_ok).count())
        .sum()
}

/// A push, directly or through a stack tool, that can start checks on a linked pull request.
fn push_command() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"{COMMAND_START}(?:git(?:\s+-[cC]\s+\S+)*\s+push|gh\s+stack\s+(?:push|submit)|cafe\s+stack\s+submit|jj\s+git\s+push)(?=$|[\s;&|)])"
        ))
        .expect("push command")
    })
}

/// The script a shell input runs, unwrapped from Codex's `sh -lc`.
fn shell_script(input: &str) -> String {
    static WRAPPER: OnceLock<Regex> = OnceLock::new();
    static PIECE: OnceLock<regex::Regex> = OnceLock::new();
    let wrapper = WRAPPER.get_or_init(|| {
        Regex::new(r#"^\s*(?:\S*/)?(?:ba|z|da|k)?sh\s+-l?c\s+(?=["'])([\s\S]*)$"#)
            .expect("wrapper")
    });
    let Some(wrapped) = wrapper
        .captures(input)
        .ok()
        .flatten()
        .and_then(|c| c.get(1).map(|m| m.as_str().to_owned()))
    else {
        return input.to_owned();
    };
    let piece = PIECE.get_or_init(|| {
        regex::Regex::new(r#""((?:\\[\s\S]|[^"\\])*)"|'([^']*)'|\\([\s\S])|(\S)"#).expect("piece")
    });
    piece
        .captures_iter(&wrapped)
        .map(|c| {
            if let Some(double) = c.get(1) {
                unescape_double(double.as_str())
            } else {
                c.get(2)
                    .or_else(|| c.get(3))
                    .or_else(|| c.get(4))
                    .map_or(String::new(), |m| m.as_str().to_owned())
            }
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Carried {
    Escape,
    Text,
    Heredoc,
}

#[derive(Clone, Copy)]
struct Piece {
    start: usize,
    end: usize,
    kind: Carried,
    opener: Option<usize>,
}

fn starts_with(chars: &[char], at: usize, text: &str) -> bool {
    let mut index = at;
    for wanted in text.chars() {
        if chars.get(index) != Some(&wanted) {
            return false;
        }
        index += 1;
    }
    true
}

fn index_of(chars: &[char], wanted: char, from: usize) -> Option<usize> {
    (from..chars.len()).find(|i| chars[*i] == wanted)
}

fn text_of(chars: &[char], from: usize, to: usize) -> String {
    let to = to.min(chars.len());
    if from >= to {
        return String::new();
    }
    chars[from..to].iter().collect()
}

/// `HEREDOC_OPENER` read at `at`: where its opener ends and its tag.
fn heredoc_opener(chars: &[char], at: usize) -> Option<(usize, String)> {
    if !starts_with(chars, at, "<<") {
        return None;
    }
    let mut index = at + 2;
    if chars.get(index) == Some(&'-') {
        index += 1;
    }
    while matches!(chars.get(index), Some(' ' | '\t')) {
        index += 1;
    }
    let quote = match chars.get(index) {
        Some(q @ ('\'' | '"')) => {
            index += 1;
            Some(*q)
        }
        _ => None,
    };
    let tag_start = index;
    while chars
        .get(index)
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
    {
        index += 1;
    }
    if index == tag_start {
        return None;
    }
    let tag = text_of(chars, tag_start, index);
    if let Some(quote) = quote {
        if chars.get(index) != Some(&quote) {
            return None;
        }
        index += 1;
    }
    Some((index, tag))
}

/// Where a heredoc body starting after the newline at `line_start` ends, or at EOF.
fn heredoc_body_end(chars: &[char], line_start: usize, tag: &str) -> usize {
    let mut line_start = Some(line_start);
    while let Some(start) = line_start {
        let line_end = index_of(chars, '\n', start + 1);
        let end = line_end.unwrap_or(chars.len());
        if text_of(chars, start + 1, end).trim() == tag {
            return end;
        }
        line_start = line_end;
    }
    chars.len()
}

fn heredoc_end(chars: &[char], at: usize) -> Option<usize> {
    let (end, tag) = heredoc_opener(chars, at)?;
    let line_start = index_of(chars, '\n', end)?;
    Some(heredoc_body_end(chars, line_start, &tag))
}

/// Where a double-quoted string opened at `at` ends. A heredoc `$(` opens inside it is read first.
fn double_quote_end(chars: &[char], at: usize) -> usize {
    let mut index = at + 1;
    while index < chars.len() {
        let char = chars[index];
        if char == '"' {
            return index + 1;
        }
        if char == '\\' {
            index += 2;
            continue;
        }
        if starts_with(chars, index, "$(") {
            let mut opener = index + 2;
            while opener < chars.len() && !matches!(chars[opener], '"' | '(' | ')') {
                if starts_with(chars, opener, "<<") {
                    break;
                }
                opener += 1;
            }
            index = heredoc_end(chars, opener).unwrap_or(index + 2);
            continue;
        }
        index += 1;
    }
    chars.len()
}

/// `carriedText`: the escapes, quoted strings, comments and heredoc bodies a script carries
/// rather than runs, read in one left-to-right scan as the shell does.
fn carried_text(chars: &[char]) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = Vec::new();
    let mut pending: Vec<(usize, String)> = Vec::new();
    let mut word_start = true;
    let mut index = 0;
    let len = chars.len();
    macro_rules! carry {
        ($end:expr, $kind:expr) => {{
            let end: usize = $end;
            pieces.push(Piece {
                start: index,
                end: end.min(len),
                kind: $kind,
                opener: None,
            });
            index = end;
            word_start = false;
        }};
    }
    while index < len {
        let char = chars[index];
        if char == '\n' && !pending.is_empty() {
            for (opener, tag) in std::mem::take(&mut pending) {
                if index >= len {
                    break;
                }
                let end = heredoc_body_end(chars, index, &tag);
                pieces.push(Piece {
                    start: index,
                    end,
                    kind: Carried::Heredoc,
                    opener: Some(opener),
                });
                index = end;
            }
        } else if char == '\\' {
            carry!(index + 2, Carried::Escape);
        } else if starts_with(chars, index, "$'") {
            let mut end = index + 2;
            while end < len && chars[end] != '\'' {
                end += if chars[end] == '\\' { 2 } else { 1 };
            }
            carry!(end + 1, Carried::Text);
        } else if char == '\'' {
            let close = index_of(chars, '\'', index + 1);
            carry!(close.map_or(len, |c| c + 1), Carried::Text);
        } else if char == '"' {
            carry!(double_quote_end(chars, index), Carried::Text);
        } else if char == '#' && word_start {
            let line_end = index_of(chars, '\n', index);
            carry!(line_end.unwrap_or(len), Carried::Text);
        } else if starts_with(chars, index, "<<<") {
            // A here-string, not a heredoc whose tag starts after its second `<`.
            index += 3;
            word_start = false;
        } else {
            match (char == '<')
                .then(|| heredoc_opener(chars, index))
                .flatten()
            {
                Some((end, tag)) => {
                    pending.push((index, tag));
                    index = end;
                    word_start = false;
                }
                None => {
                    word_start = char.is_whitespace() || matches!(char, ';' | '&' | '|' | '(');
                    index += 1;
                }
            }
        }
    }
    pieces
}

fn replace_carried_text(
    chars: &[char],
    pieces: &[Piece],
    replace: impl Fn(&Piece) -> String,
) -> String {
    let mut result = String::new();
    let mut index = 0;
    for piece in pieces {
        result.push_str(&text_of(chars, index, piece.start));
        result.push_str(&replace(piece));
        index = piece.end;
    }
    result.push_str(&text_of(chars, index, chars.len()));
    result
}

/// `shellCode`: the commands a script runs, without the text it carries.
fn shell_code(script: &str) -> String {
    let chars: Vec<char> = script.chars().collect();
    let pieces = carried_text(&chars);
    replace_carried_text(&chars, &pieces, |piece| match piece.kind {
        Carried::Escape => text_of(&chars, piece.start, piece.end),
        Carried::Heredoc => String::new(),
        Carried::Text => "''".to_owned(),
    })
}

/// `COMMAND_SEPARATORS` in `chars`: each separator's start and length.
fn separators(chars: &[char]) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if starts_with(chars, index, "&&") || starts_with(chars, index, "||") {
            found.push((index, 2));
            index += 2;
        } else if matches!(chars[index], ';' | '|' | '\n') {
            found.push((index, 1));
            index += 1;
        } else {
            index += 1;
        }
    }
    found
}

fn split_commands(code: &str) -> Vec<String> {
    let chars: Vec<char> = code.chars().collect();
    let mut parts = Vec::new();
    let mut start = 0;
    for (at, len) in separators(&chars) {
        parts.push(text_of(&chars, start, at));
        start = at + len;
    }
    parts.push(text_of(&chars, start, chars.len()));
    parts
}

/// `shellSegments`: the script split at the separators in its code, carried text intact and
/// each heredoc body kept with the segment that opened it.
fn shell_segments(script: &str) -> Vec<String> {
    let chars: Vec<char> = script.chars().collect();
    let pieces = carried_text(&chars);
    let masked: Vec<char> = replace_carried_text(&chars, &pieces, |piece| {
        "_".repeat(piece.end.saturating_sub(piece.start))
    })
    .chars()
    .collect();
    let heredocs: Vec<&Piece> = pieces
        .iter()
        .filter(|p| p.kind == Carried::Heredoc)
        .collect();
    let mut body = 0;
    let mut owner = 0;
    let mut slice = |from: usize, to: usize| {
        let mut text = String::new();
        let mut pos = from;
        while let Some(h) = heredocs.get(body).filter(|h| h.start < to) {
            text.push_str(&text_of(&chars, pos, h.start));
            pos = h.end;
            body += 1;
        }
        text.push_str(&text_of(&chars, pos, to));
        while let Some(h) = heredocs
            .get(owner)
            .filter(|h| h.opener.is_some_and(|o| o < to))
        {
            text.push_str(&text_of(&chars, h.start, h.end));
            owner += 1;
        }
        text
    };
    let mut segments = Vec::new();
    let mut start = 0;
    for (at, len) in separators(&masked) {
        segments.push(slice(start, at));
        start = at + len;
    }
    segments.push(slice(start, chars.len()));
    segments
}

/// `isPushCommand`.
pub fn is_push_command(input: &str) -> bool {
    push_command()
        .is_match(&shell_code(&shell_script(input)))
        .unwrap_or(false)
}

/// A change request a shell command opened, keyed as its link is.
#[derive(Debug, Clone, PartialEq)]
pub struct Created {
    pub host: String,
    pub repository: String,
    pub number: u64,
    pub url: String,
}

impl Created {
    pub fn key(&self) -> String {
        format!("{}/{}#{}", self.host, self.repository, self.number)
    }
}

/// `changeRequestsCreatedBy`: URLs on lines of their own in the output of a command that runs a
/// host's create command. One the command also names existed before it ran; more URLs than
/// create commands means something else printed some, so none are taken.
pub fn created_by(input: &str, output: &str) -> Vec<Created> {
    static LISTS: OnceLock<regex::Regex> = OnceLock::new();
    static URL_LINE: OnceLock<regex::Regex> = OnceLock::new();
    if !is_create_command(input) {
        return Vec::new();
    }
    let script = shell_script(input);
    let code = shell_code(&script);
    let creates = create_command_count(&code);
    if creates == 0 {
        return Vec::new();
    }
    let other_commands = split_commands(&code)
        .into_iter()
        .filter(|part| create_command_count(part) == 0)
        .collect::<Vec<_>>()
        .join("\n");
    let lists = LISTS.get_or_init(|| {
        regex::Regex::new(
            r"\b(?:gh\s+(?:pr\s+(?:list|status)|search\s+prs|api)|glab\s+(?:mr\s+list|api))\b",
        )
        .expect("lists")
    });
    if lists.is_match(&other_commands) {
        return Vec::new();
    }
    let other_script = shell_segments(&script)
        .into_iter()
        .filter(|segment| create_command_count(&shell_code(segment)) == 0)
        .collect::<Vec<_>>()
        .join("\n");
    let creators: Vec<&str> = create_runs()
        .iter()
        .filter(|(_, run)| run.is_match(&code).unwrap_or(false))
        .map(|(kind, _)| *kind)
        .collect();
    let url_line = URL_LINE
        .get_or_init(|| regex::Regex::new(r"(?m)^[ \t]*(https?://\S+)[ \t]*$").expect("url line"));
    let mut created: Vec<Created> = Vec::new();
    for captures in url_line.captures_iter(output) {
        let url = captures.get(1).map_or("", |m| m.as_str());
        let Some(parsed) = crate::mcp::tools::pull_requests::parse_change_request_url(url) else {
            continue;
        };
        // Only the host whose create command ran can have printed a new change request.
        if !creators.contains(&parsed.kind) {
            continue;
        }
        let named = Regex::new(&format!(
            r#"(?:^|(?<=[\s#/=("'])){}(?=$|[\s);&|/"'])"#,
            parsed.number
        ))
        .expect("named");
        // Quoted text in the other commands counts, as in `printf '.../pull/12'`.
        if named.is_match(&other_script).unwrap_or(false) {
            continue;
        }
        let authority = parsed.authority.as_deref().unwrap_or(&parsed.host);
        let canonical = crate::mcp::tools::pull_requests::canonical_repository_key(&format!(
            "{}/{}",
            authority.trim().to_lowercase(),
            parsed.repository.trim().to_lowercase()
        ));
        let (host, repository) = canonical.split_once('/').unwrap_or((&canonical, ""));
        let next = Created {
            host: host.to_owned(),
            repository: repository.to_owned(),
            number: parsed.number,
            url: url.to_owned(),
        };
        match created.iter_mut().find(|c| c.key() == next.key()) {
            Some(existing) => *existing = next,
            None => created.push(next),
        }
    }
    if created.len() > creates {
        Vec::new()
    } else {
        created
    }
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

    #[test]
    fn links_what_a_create_command_printed() {
        let url = "https://github.com/Acme/Widgets/pull/12";
        let created = created_by("gh pr create --fill", &format!("Creating\n{url}\n"));
        assert_eq!(created.len(), 1);
        assert_eq!(created[0].key(), "github.com/acme/widgets#12");
        assert!(created_by("echo 'gh pr create'", &format!("{url}\n")).is_empty());
        assert!(created_by("gh pr create && gh pr list", &format!("{url}\n")).is_empty());
        assert!(created_by("gh pr create; gh pr view 12", &format!("{url}\n")).is_empty());
        assert!(created_by("glab mr create", &format!("{url}\n")).is_empty());
        assert_eq!(
            created_by(
                r#"/bin/zsh -lc "gh pr create --title \"x\" --body \"$(cat <<'EOF'
body 12
EOF
)\"""#,
                &format!("{url}\n")
            )
            .len(),
            1
        );
    }

    #[test]
    fn finds_pushes_where_commands_start() {
        assert!(is_push_command("git push -u origin feature"));
        assert!(is_push_command("cd x && git -c a=b push"));
        assert!(is_push_command(r#"/bin/zsh -lc 'git push'"#));
        assert!(!is_push_command("echo 'git push'"));
        assert!(!is_push_command("git pushx"));
        assert!(is_push_command("gh stack submit"));
    }
}
