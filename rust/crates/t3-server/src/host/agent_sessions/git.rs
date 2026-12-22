//! Which repository a transcript's folder belongs to, read from its files alone
//! (`AgentSessionScanner.readGitIdentities`).

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use futures_util::stream::{StreamExt, iter};
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::runtime::Handle;

use crate::forge::identity::{repository_key_from_remote, repository_path_from_remote};
use crate::time::now_ms;
use crate::workspace::paths::{basename, dirname, join, resolve};

const READ_DEADLINE: Duration = Duration::from_secs(2);
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const READ_CONCURRENCY: usize = 16;
/// A path that blocked a read is skipped for a while, then tried again in case it was fixed.
const BLOCKED_RETRY_MS: i64 = 5 * 60 * 1000;
const MAX_BLOCKED: usize = 1024;

/// Opening a file can wait for ever, on a macOS consent prompt or a FIFO without a writer, and a
/// blocked thread cannot be freed. A `cat` child can be killed.
async fn cat(path: &str) -> Result<String, ()> {
    run("cat", &["--", path])
        .await
        .map(Option::unwrap_or_default)
}

/// Standard output of a command that succeeded, `None` when it failed, an error when it hung.
async fn run(command: &str, args: &[&str]) -> Result<Option<String>, ()> {
    let Ok(mut child) = tokio::process::Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    else {
        return Ok(None);
    };
    let read = async {
        let mut out = Vec::new();
        if let Some(stdout) = child.stdout.as_mut() {
            let _ = stdout.take(MAX_FILE_BYTES).read_to_end(&mut out).await;
            // Read the rest, so a long file ends the child instead of blocking it.
            let _ = tokio::io::copy(stdout, &mut tokio::io::sink()).await;
        }
        let done = child.wait().await.is_ok_and(|status| status.success());
        done.then(|| String::from_utf8_lossy(&out).into_owned())
    };
    tokio::time::timeout(READ_DEADLINE, read)
        .await
        .map_err(|_| ())
}

fn blocked() -> std::sync::MutexGuard<'static, HashMap<String, i64>> {
    static BLOCKED: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Mutex::default);
    BLOCKED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Small files by path; "" for one that is missing, unreadable or blocked.
fn read_files(paths: Vec<String>) -> HashMap<String, String> {
    let now = now_ms();
    let mut unique = paths;
    unique.sort();
    unique.dedup();
    let read = |path: String| async move {
        if blocked().get(&path).is_some_and(|until| *until > now) {
            return (path, String::new());
        }
        let text = cat(&path).await;
        let mut blocked = blocked();
        blocked.remove(&path);
        if text.is_err() {
            if blocked.len() >= MAX_BLOCKED
                && let Some(oldest) = blocked
                    .iter()
                    .min_by_key(|(_, at)| **at)
                    .map(|(p, _)| p.clone())
            {
                blocked.remove(&oldest);
            }
            blocked.insert(path.clone(), now + BLOCKED_RETRY_MS);
        }
        drop(blocked);
        (path, text.unwrap_or_default())
    };
    Handle::current().block_on(
        iter(unique)
            .map(read)
            .buffer_unordered(READ_CONCURRENCY)
            .collect(),
    )
}

pub enum Identity {
    Repository(Value),
    Worktree {
        git_dir: String,
        /// The main checkout, when the shared git folder sits in one.
        main: Option<String>,
        git: Option<Value>,
    },
    NotGit,
}

/// `parseGitfileTarget`.
fn gitfile_target(text: &str) -> Option<&str> {
    Some(
        text.strip_prefix("gitdir: ")?
            .trim_end_matches(['\r', '\n']),
    )
    .filter(|t| !t.is_empty())
}

/// Every folder's repository, in three rounds of reads at once.
pub fn identities(directories: &[String]) -> HashMap<String, Identity> {
    static WORKTREE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\\/]worktrees[\\/][^\\/]+[\\/]?$").expect("worktree path"));
    let mut out = HashMap::new();
    // (folder, git folder, a linked worktree's own git folder)
    let mut repositories: Vec<(&String, String, Option<String>)> = Vec::new();
    let mut pointers = Vec::new();
    for directory in directories {
        let git_path = join(&[directory, ".git"]);
        match std::fs::metadata(&git_path) {
            Err(_) => {
                out.insert(directory.clone(), Identity::NotGit);
            }
            Ok(stats) if stats.is_dir() => repositories.push((directory, git_path, None)),
            Ok(_) => pointers.push((directory, git_path)),
        }
    }
    let texts = read_files(pointers.iter().map(|(_, path)| path.clone()).collect());
    let mut linked = Vec::new();
    for (directory, git_path) in pointers {
        let Some(target) = texts.get(&git_path).and_then(|text| gitfile_target(text)) else {
            out.insert(directory.clone(), Identity::NotGit);
            continue;
        };
        let git_dir = resolve(&[directory, target]);
        if WORKTREE.is_match(&git_dir) {
            linked.push((directory, git_dir));
        } else {
            repositories.push((directory, git_dir, None));
        }
    }
    let common = |git_dir: &str| join(&[git_dir, "commondir"]);
    let texts = read_files(linked.iter().map(|(_, dir)| common(dir)).collect());
    for (directory, git_dir) in linked {
        let shared = texts.get(&common(&git_dir)).map_or("", |text| text.trim());
        if shared.is_empty() {
            let identity = Identity::Worktree {
                git_dir,
                main: None,
                git: None,
            };
            out.insert(directory.clone(), identity);
        } else {
            repositories.push((directory, resolve(&[&git_dir, shared]), Some(git_dir)));
        }
    }
    let config = |git_dir: &str| join(&[git_dir, "config"]);
    let texts = read_files(repositories.iter().map(|(_, dir, _)| config(dir)).collect());
    for (directory, git_dir, own) in repositories {
        let text = texts.get(&config(&git_dir)).map_or("", String::as_str);
        let origin = origin_url(text);
        let git = json!({
            "remoteKey": origin.as_deref().map(repository_key_from_remote),
            "repository": origin.as_deref().and_then(repository_path_from_remote),
        });
        let identity = match own {
            // A bare repository has no main checkout, so its worktrees stand on their own.
            Some(own) if !is_bare(text) => Identity::Worktree {
                git_dir: own,
                // Only a shared folder named .git sits in its checkout, and a config that cannot
                // be read cannot rule out a bare repository.
                main: (!text.is_empty() && basename(&git_dir) == ".git").then(|| dirname(&git_dir)),
                git: Some(git),
            },
            _ => Identity::Repository(git),
        };
        out.insert(directory.clone(), identity);
    }
    out
}

/// The branch checked out in a linked worktree.
pub fn worktree_branch(directory: &str, git_dir: &str) -> Option<String> {
    let ascii = |text: &str| {
        text.trim_matches([' ', '\t', '\n', '\r', '\u{c}', '\u{b}'])
            .to_owned()
    };
    let named = |text: &str, prefix: &str| {
        let name = ascii(text).strip_prefix(prefix)?.to_owned();
        (!name.is_empty() && !name.contains(['\n', '\r', '\u{2028}', '\u{2029}'])).then_some(name)
    };
    let head = join(&[git_dir, "HEAD"]);
    let text = read_files(vec![head.clone()]).remove(&head)?;
    let branch = named(&text, "ref: refs/heads/")?;
    if branch != ".invalid" {
        return Some(branch);
    }
    // Reftable repositories keep this placeholder in HEAD, so only Git knows the branch.
    let args = ["-C", directory, "symbolic-ref", "--quiet", "HEAD"];
    let answer = Handle::current()
        .block_on(run("git", &args))
        .ok()
        .flatten()?;
    named(&answer, "refs/heads/")
}

/// Git's config lines, with continued ones joined; a line with an open quote is dropped.
fn config_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let (mut pending, mut quoted) = (String::new(), false);
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let mut continued = false;
        if line.ends_with('\\') || !pending.is_empty() {
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => quoted = !quoted,
                    '#' | ';' if !quoted => break,
                    '\\' => continued = chars.next().is_none(),
                    _ => {}
                }
            }
        }
        if continued {
            pending.push_str(&line[..line.len() - 1]);
            continue;
        }
        if !quoted {
            lines.push(format!("{pending}{line}"));
        }
        pending.clear();
        quoted = false;
    }
    if !pending.is_empty() && !quoted {
        lines.push(pending);
    }
    lines
}

/// Git trims only ASCII space.
fn git_trim(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\n', '\r', '\u{c}', '\u{b}'])
}

fn config_value(raw: &str) -> String {
    let (mut out, mut quoted) = (String::new(), false);
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next().unwrap_or('\\')),
            '"' => quoted = !quoted,
            '#' | ';' if !quoted => break,
            _ => out.push(c),
        }
    }
    git_trim(&out).to_owned()
}

/// `parseOriginUrlFromGitConfig`: origin's URL, else the first remote's.
fn origin_url(text: &str) -> Option<String> {
    static HEADER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)^\[\s*remote(?:\s+"((?:\\.|[^"\\])+)"|\.([^\]\s]+))\s*\](.*)$"#)
            .expect("remote header")
    });
    static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\(.)").expect("escape"));
    static URL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)^url\s*=\s*(.*)$").expect("url setting"));
    let (mut section, mut first) = (None::<String>, None);
    for raw in config_lines(text) {
        let mut line = git_trim(&raw).to_owned();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(header) = HEADER.captures(&line) {
            section = match (header.get(1), header.get(2)) {
                (Some(quoted), _) => Some(ESCAPE.replace_all(quoted.as_str(), "$1").into_owned()),
                (None, dotted) => dotted.map(|name| name.as_str().to_lowercase()),
            };
            line = git_trim(&header[3]).to_owned();
        } else if line.starts_with('[') {
            section = None;
            continue;
        }
        let Some(section) = &section else {
            continue;
        };
        let Some(url) = URL.captures(&line).map(|found| config_value(&found[1])) else {
            continue;
        };
        if url.is_empty() {
            continue;
        }
        if section == "origin" {
            return Some(url);
        }
        first.get_or_insert(url);
    }
    first
}

/// `isTrueGitConfigValue`: Git reads a boolean from a word or a 32-bit integer.
fn is_true(value: &str) -> bool {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([+-]?)(0x[0-9a-f]+|0[0-7]*|[1-9][0-9]*)([kmg]?)$").expect("git number")
    });
    if matches!(value, "true" | "yes" | "on") {
        return true;
    }
    let Some(parts) = NUMBER.captures(value) else {
        return false;
    };
    let digits = &parts[2];
    let magnitude = match digits.strip_prefix("0x") {
        Some(hex) => i64::from_str_radix(hex, 16),
        None => i64::from_str_radix(digits, if digits.starts_with('0') { 8 } else { 10 }),
    };
    let scale = match &parts[3] {
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => 1,
    };
    let sign = if &parts[1] == "-" { -1 } else { 1 };
    magnitude
        .ok()
        .and_then(|number| number.checked_mul(scale)?.checked_mul(sign))
        .is_some_and(|number| number != 0 && i32::try_from(number).is_ok())
}

/// `isBareGitConfig`.
fn is_bare(text: &str) -> bool {
    static HEADER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\[\s*([^\]]*?)\s*\](.*)$").expect("section header"));
    static BARE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^bare\s*(?:=(.*)|[#;].*)?$").expect("bare setting"));
    let (mut in_core, mut bare) = (false, false);
    for raw in config_lines(text) {
        let mut line = raw.trim().to_owned();
        if let Some(header) = HEADER.captures(&line) {
            in_core = header[1].eq_ignore_ascii_case("core");
            line = header[2].trim().to_owned();
        }
        if !in_core {
            continue;
        }
        if let Some(setting) = BARE.captures(&line) {
            bare = setting
                .get(1)
                .is_none_or(|value| is_true(&config_value(value.as_str()).to_lowercase()));
        }
    }
    bare
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_git_config_like_git() {
        let config = "[remote \"fork\"]\n url = git@x:a/fork.git\n[Remote \"origin\"] url = \"https://h/a b\\\n/c\" # note\n";
        assert_eq!(origin_url(config).as_deref(), Some("https://h/a b/c"));
        assert_eq!(origin_url("[remote.Fork]\nurl=x\n").as_deref(), Some("x"));
        assert_eq!(origin_url("[branch \"a\"]\nurl=x\n"), None);
        assert!(is_bare("[core]\n\tbare = true\n"));
        assert!(is_bare("[core] bare\n"));
        assert!(!is_bare("[core]\nbare = 0\n[other]\nbare = true\n"));
        assert!(!is_bare("[core]\nbare = 4g\n"));
    }
}
