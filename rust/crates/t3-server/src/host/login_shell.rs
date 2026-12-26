//! `readLoginShellVariables` (`apps/server/src/os-jank.ts`, `@t3tools/shared/shell`): variables
//! from the user's login shell, where a desktop launch never saw their exports. Each value is
//! printed between markers by `printenv`, so profile output around it cannot be mistaken for it.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt as _;

/// `LOGIN_SHELL_TIMEOUT`.
const TIMEOUT: Duration = Duration::from_secs(5);
const DEBUG_TRAP_SHELLS: [&str; 5] = ["bash", "zsh", "sh", "ksh", "ksh93"];
/// Network PATH entries must be probed inside the shell's deadline.
const PRINTENV_LOOKUP: &str = "/bin/sh -c 'command -v printenv || { [ -n \"$1\" ] && PATH=\"$1\" command -v printenv; } || printf %s /usr/bin/printenv' t3";

fn trim_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn account() -> Option<nix::unistd::User> {
    nix::unistd::User::from_uid(nix::unistd::Uid::current()).ok()?
}

/// The account's home folder, for a process started without `HOME`.
pub fn account_home() -> Option<std::path::PathBuf> {
    account().map(|account| account.dir)
}

/// `listUserShells`: `$SHELL`, then the account's shell.
pub fn user_shells() -> Vec<String> {
    let own = account().map(|account| account.shell.to_string_lossy().into_owned());
    let chosen = std::env::var("SHELL").ok();
    let mut shells: Vec<String> = [chosen, own]
        .iter()
        .filter_map(|shell| trim_non_empty(shell.as_deref()))
        .collect();
    shells.dedup();
    shells
}

/// `listLoginShellCandidates`: the user's shells, then the system's usual one.
pub fn candidates() -> Vec<String> {
    let mut shells = user_shells();
    let usual = if cfg!(target_os = "macos") {
        "/bin/zsh"
    } else {
        "/bin/bash"
    };
    if !shells.iter().any(|shell| shell == usual) {
        shells.push(usual.to_owned());
    }
    shells
}

fn start_marker(name: &str) -> String {
    format!("__T3CODE_ENV_{name}_START__")
}

fn end_marker(name: &str) -> String {
    format!("__T3CODE_ENV_{name}_END__")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// `path.posix.resolve` of an absolute or relative PATH entry, against the working directory.
fn posix_resolve(entry: &str) -> String {
    let base = if entry.starts_with('/') {
        String::new()
    } else {
        std::env::current_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_default()
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(entry.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// `buildEnvironmentCaptureCommand` for a POSIX-like shell, fish or nushell.
fn capture_command(shell: &str, names: &[String]) -> String {
    let executable = std::path::Path::new(shell)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let nushell = executable.starts_with("nu");
    let syntax = if executable == "fish" {
        Some(("set -l __T3CODE_PRINTENV (", "; or "))
    } else if DEBUG_TRAP_SHELLS.contains(&executable.as_str())
        || executable == "dash"
        || executable == "ash"
    {
        Some(("__T3CODE_PRINTENV=$(", " || "))
    } else {
        None
    };
    let inherited: Vec<String> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(posix_resolve)
        .collect();
    let inherited = inherited.join(":");
    let escaped = if executable == "fish" {
        inherited.replace('\\', "\\\\").replace('\'', "\\'")
    } else {
        inherited.replace('\'', "'\\''")
    };
    let (assignment, or_else) = syntax.unwrap_or(("__T3CODE_PRINTENV=$(", " || "));
    let resolve_printenv = format!("{assignment}{PRINTENV_LOOKUP} '{escaped}'); ");
    let capture: Vec<String> = names
        .iter()
        .map(|name| {
            if nushell {
                let default = if name == "PATH" {
                    "if ($env.PATH? | describe | str starts-with 'list') { $env.PATH | each {|p| if ($p | str starts-with '~') { $p | path expand --no-symlink } else { $p } } | str join (char esep) } else { $env.PATH? | default '' }".to_owned()
                } else {
                    format!("$env.{name}? | default ''")
                };
                let value = format!(
                    "if $env.{name}? == null {{ '' }} else if $env.ENV_CONVERSIONS?.{name}?.to_string? != null {{ $env.{name} | do $env.ENV_CONVERSIONS.{name}.to_string $env.{name} }} else {{ {default} }}"
                );
                return format!(
                    "print '{}'; print ({value}); print '{}'",
                    start_marker(name),
                    end_marker(name)
                );
            }
            let print = if syntax.is_some() {
                format!("printenv {name}{or_else}\"$__T3CODE_PRINTENV\" {name}{or_else}true")
            } else {
                format!("printenv {name} || true")
            };
            format!(
                "printf '%s\\n' '{}'; {print}; printf '%s\\n' '{}'",
                start_marker(name),
                end_marker(name)
            )
        })
        .collect();
    let capture = capture.join("; ");
    let command = if syntax.is_some() {
        format!("{resolve_printenv}{capture}")
    } else {
        capture
    };
    // A DEBUG trap that echoes each command would print the markers.
    if DEBUG_TRAP_SHELLS.contains(&executable.as_str()) {
        format!("(trap - DEBUG) 2>/dev/null && trap - DEBUG; {command}")
    } else {
        command
    }
}

/// `extractEnvironmentValue`: the end marker counts only as a line of its own.
fn extract_value(output: &str, name: &str) -> Option<String> {
    let start = start_marker(name);
    let end = end_marker(name);
    let value_start = output.find(&start)? + start.len();
    let rest = &output[value_start..];
    let mut search = 0;
    let end_at = loop {
        let found = rest[search..].find(&end)? + search;
        let before_newline = rest[..found].ends_with('\n');
        let after = &rest[found + end.len()..];
        if before_newline
            && (after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n"))
        {
            let cut = if rest[..found].ends_with("\r\n") {
                found - 2
            } else {
                found - 1
            };
            break cut;
        }
        search = found + end.len();
    };
    let value = &rest[..end_at];
    let value = value
        .strip_prefix("\r\n")
        .or_else(|| value.strip_prefix('\n'))
        .unwrap_or(value);
    (!value.is_empty()).then(|| value.to_owned())
}

/// What a login shell said when it was asked for some variables.
pub enum Answer {
    /// Those it sets; none when it failed.
    Values(HashMap<String, String>),
    TimedOut,
}

pub async fn ask(shell: &str, names: &[String], timeout: Duration) -> Answer {
    let run = async {
        let mut child = tokio::process::Command::new(shell)
            .args(["-ilc", &capture_command(shell, names)])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let mut text = Vec::new();
        let _ = child.stdout.take()?.read_to_end(&mut text).await;
        let status = child.wait().await.ok()?;
        status
            .success()
            .then(|| String::from_utf8_lossy(&text).into_owned())
    };
    let Ok(output) = tokio::time::timeout(timeout, run).await else {
        return Answer::TimedOut;
    };
    let output = output.unwrap_or_default();
    let values = names
        .iter()
        .filter_map(|name| extract_value(&output, name).map(|value| (name.clone(), value)));
    Answer::Values(values.collect())
}

/// `readLoginShellVariables`: the named variables the login shell sets; nothing when it can't be
/// read or a name is not one it could print.
pub async fn read_variables(names: &[String]) -> HashMap<String, String> {
    if names.is_empty() || !names.iter().all(|name| valid_name(name)) {
        return HashMap::new();
    }
    let Some(shell) = candidates().into_iter().next() else {
        return HashMap::new();
    };
    match ask(&shell, names, TIMEOUT).await {
        Answer::Values(values) => values,
        Answer::TimedOut => HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_from_between_their_markers() {
        let output = "noise\n__T3CODE_ENV_A_START__\nline1\n__T3CODE_ENV_A_END__ inside\nline2\n__T3CODE_ENV_A_END__\n__T3CODE_ENV_B_START__\n__T3CODE_ENV_B_END__\n";
        assert_eq!(
            extract_value(output, "A").as_deref(),
            Some("line1\n__T3CODE_ENV_A_END__ inside\nline2")
        );
        assert_eq!(extract_value(output, "B"), None);
        assert_eq!(extract_value(output, "C"), None);
    }
}
