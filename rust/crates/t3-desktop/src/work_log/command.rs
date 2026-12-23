//! A shell command as a row names it (`client-runtime/src/work-log/commandLabel.ts`): without the
//! `bash -lc "…"` a provider wraps it in, and the program it runs.

/// The most nested wrappers looked through.
const DEPTH: u8 = 8;

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ash", "ksh", "fish"];
const WINDOWS_SHELLS: &[&str] = &["cmd", "powershell", "pwsh"];

/// Commands before the one worth naming.
const SETUP: &[&str] = &[
    "!", "#", ".", ":", "[", "[[", "alias", "bg", "bind", "cd", "declare", "dirs", "disown",
    "eval", "export", "fg", "hash", "history", "jobs", "let", "local", "popd", "pushd", "read",
    "readonly", "set", "setopt", "shift", "shopt", "source", "test", "trap", "true", "type",
    "typeset", "ulimit", "umask", "unalias", "unset", "unsetopt", "wait",
];

/// Shell syntax: what runs inside can't be named from its first word.
const SYNTAX: &[&str] = &[
    "and", "begin", "break", "case", "continue", "coproc", "do", "done", "elif", "else", "end",
    "esac", "exit", "false", "fi", "for", "foreach", "function", "if", "in", "not", "or", "repeat",
    "return", "select", "switch", "then", "until", "while",
];

/// One segment's words, and where the segment ends.
struct Segment {
    words: Vec<String>,
    end: usize,
    /// More commands follow.
    more: bool,
}

/// Splits off the first command of `text`, unquoting its words. `None` when a quote stays open.
fn segment(text: &str) -> Option<Segment> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\'' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()?.1 {
                        '\'' => break,
                        c => word.push(c),
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()?.1 {
                        '"' => break,
                        '\\' => match chars.next()?.1 {
                            c @ ('"' | '\\' | '$' | '`') => word.push(c),
                            '\n' => {}
                            c => {
                                word.push('\\');
                                word.push(c);
                            }
                        },
                        c => word.push(c),
                    }
                }
            }
            '\\' => match chars.next() {
                Some((_, '\n')) | None => {}
                Some((_, c)) => word.get_or_insert_default().push(c),
            },
            ' ' | '\t' | '\r' => words.extend(word.take()),
            // `2>&1` and `&>file` are redirections, not separators.
            '&' if word.as_deref().is_some_and(|word| word.ends_with('>'))
                || chars.peek().is_some_and(|(_, next)| *next == '>') =>
            {
                word.get_or_insert_default().push(c);
            }
            ';' | '|' | '&' | '\n' => {
                words.extend(word.take());
                let mut end = at + c.len_utf8();
                while let Some((_, next)) =
                    chars.next_if(|(_, next)| matches!(next, ';' | '|' | '&' | '\n'))
                {
                    end += next.len_utf8();
                }
                let more = !text[end..].trim().is_empty();
                return Some(Segment { words, end, more });
            }
            '#' if word.is_none() => while chars.next_if(|(_, next)| *next != '\n').is_some() {},
            c => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    Some(Segment {
        words,
        end: text.len(),
        more: false,
    })
}

fn base_name(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    name.strip_suffix(".exe").unwrap_or(name).to_owned()
}

/// The script a shell runs with `-c`, when that is all the command does.
fn script(words: &[String]) -> Option<&str> {
    let shell = base_name(words.first()?).to_lowercase();
    let mut at = 1;
    if SHELLS.contains(&shell.as_str()) {
        let mut command = false;
        while let Some(option) = words.get(at).filter(|word| word.starts_with(['-', '+'])) {
            let short = !option.starts_with("--");
            command |= option == "--command" || (short && option.contains('c'));
            // `-o pipefail` and `--rcfile path` take the next word.
            let valued = (short && option.ends_with(['o', 'O']))
                || matches!(option.as_str(), "--rcfile" | "--init-file");
            at += 1 + usize::from(valued);
        }
        if !command {
            return None;
        }
    } else if WINDOWS_SHELLS.contains(&shell.as_str()) {
        at = 1 + words
            .iter()
            .skip(1)
            .position(|word| matches!(word.to_lowercase().as_str(), "-command" | "-c" | "/c"))?;
        at += 1;
    } else {
        return None;
    }
    (words.len() == at + 1).then(|| words[at].as_str())
}

/// The script inside a shell wrapper around the whole command.
fn unwrapped(command: &str) -> Option<String> {
    let segment = segment(command)?;
    if segment.more || segment.end != command.len() {
        return None;
    }
    script(&segment.words).map(|script| script.trim().to_owned())
}

/// `commandDisplayText`.
pub fn display(command: &str) -> String {
    let command = command.trim();
    let shown = unwrapped(command);
    visible(shown.as_deref().unwrap_or(command))
}

/// `withVisibleControlCharacters`.
pub fn visible(command: &str) -> String {
    let shown = |c: char| match c {
        '\t' | '\n' | '\r' => c,
        '\u{7f}' => '\u{2421}',
        c if (c as u32) < 0x20 => char::from_u32(0x2400 + c as u32).unwrap_or(c),
        c => c,
    };
    command.chars().map(shown).collect()
}

/// `commandProgramName`: "cargo" for `cd x && FOO=1 sudo cargo build`.
pub fn program(command: &str) -> Option<String> {
    named(command.trim(), 0)
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn named(mut text: &str, depth: u8) -> Option<String> {
    if depth > DEPTH {
        return None;
    }
    loop {
        let segment = segment(text)?;
        match first(&segment.words, depth) {
            First::Program(program) => return Some(program),
            First::Unnamed => return None,
            First::Setup if segment.more => text = &text[segment.end..],
            First::Setup => return None,
        }
    }
}

enum First {
    Program(String),
    /// Nothing worth naming; the next command may be.
    Setup,
    Unnamed,
}

fn first(words: &[String], depth: u8) -> First {
    let mut words = words;
    loop {
        // Redirections and assignments come before the program.
        while let Some(word) = words.first() {
            let redirects = word.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
            if is_assignment(word) {
                words = &words[1..];
            } else if redirects.starts_with(['<', '>']) {
                let bare = redirects.trim_start_matches(['<', '>', '&']).is_empty();
                words = words.get(1 + usize::from(bare)..).unwrap_or(&[]);
            } else {
                break;
            }
        }
        let Some(word) = words.first() else {
            return First::Setup;
        };
        let name = base_name(word);
        if let Some(script) = script(words) {
            return named(script, depth + 1).map_or(First::Unnamed, First::Program);
        }
        let valued: &[&str] = match name.as_str() {
            "sudo" => &[
                "-u", "-g", "-h", "-p", "-C", "-D", "-r", "-t", "--user", "--group",
            ],
            "env" => &["-u", "-C", "-S", "--unset", "--chdir"],
            "timeout" => &["-k", "-s", "--kill-after", "--signal"],
            "command" | "builtin" | "exec" | "time" | "noglob" | "nocorrect" | "nohup" => &[],
            _ => break,
        };
        words = &words[1..];
        while let Some(option) = words.first().filter(|word| word.starts_with('-')) {
            let step = 1 + usize::from(valued.contains(&option.as_str()));
            words = words.get(step..).unwrap_or(&[]);
        }
        if name == "timeout" {
            words = words.get(1..).unwrap_or(&[]);
        }
        if words.is_empty() {
            return First::Program(name);
        }
    }
    let name = base_name(&words[0]);
    if SETUP.contains(&name.as_str()) {
        return First::Setup;
    }
    let odd = name.is_empty()
        || name.starts_with(|c| "<>(){}[];|&$`#!%@:".contains(c))
        || name.ends_with(|c| "){]}`".contains(c));
    if odd || SYNTAX.contains(&name.as_str()) {
        return First::Unnamed;
    }
    First::Program(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_wrapper_is_taken_off_only_when_it_is_all_there_is() {
        assert_eq!(display("/bin/zsh -lc 'ls -la | head'"), "ls -la | head");
        assert_eq!(display(r#"bash -lc "echo \"hi\"""#), r#"echo "hi""#);
        assert_eq!(display("bash -lc 'ls' && pwd"), "bash -lc 'ls' && pwd");
        assert_eq!(display("bash -lc 'ls"), "bash -lc 'ls");
        assert_eq!(display("bash run.sh"), "bash run.sh");
        assert_eq!(display("printf '\u{1b}[0m'"), "printf '\u{241b}[0m'");
    }

    #[test]
    fn the_program_is_found_behind_setup_and_wrappers() {
        for (command, program) in [
            ("printf hi", Some("printf")),
            (
                "cd /x && FOO=1 sudo -u me /usr/bin/cargo build",
                Some("cargo"),
            ),
            ("/bin/bash -lc 'set -e; git status'", Some("git")),
            ("timeout 5 env A=b node x.js 2>&1 | tail", Some("node")),
            ("for f in *; do echo $f; done", None),
            ("$TOOL run", None),
            ("cd /x", None),
        ] {
            assert_eq!(super::program(command).as_deref(), program, "{command}");
        }
    }
}
