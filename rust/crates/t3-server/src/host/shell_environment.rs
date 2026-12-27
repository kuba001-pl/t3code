//! What the user's login shell sets that a server started by systemd, launchd or a desktop icon
//! never saw: `fixPath` (`os-jank.ts`) and the probe of `DesktopShellEnvironment.ts`. A process
//! with threads cannot safely change its own environment, so the server starts itself again in
//! the same process (`exec`), before it opens anything.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::json;

use super::login_shell::{self, Answer};

/// The first argument when the login shell has already been asked, by this module or by the
/// desktop app. A variable would say so to every agent and terminal of the server as well.
pub const READY: &str = "--shell-environment-ready";
static IS_READY: AtomicBool = AtomicBool::new(false);

/// The arguments without [`READY`].
pub fn take_ready(args: &[String]) -> &[String] {
    match args {
        [first, rest @ ..] if first == READY => {
            IS_READY.store(true, Ordering::Relaxed);
            rest
        }
        _ => args,
    }
}

pub const COMMAND: &str = "__shell-environment";

/// A profile can be slow only while the machine boots; one longer wait covers it.
const FIRST_TIMEOUT: Duration = Duration::from_secs(20);
const TIMEOUT: Duration = Duration::from_secs(5);

const SERVER_NAMES: [&str; 5] = [
    "PATH",
    "__MISE_DIFF",
    "FNM_MULTISHELL_PATH",
    "JAVA_HOME",
    "T3CODE_FEATURE_FLAGS",
];
/// Taken from the shell even when the process has a value.
const SHELL_FIRST: [&str; 6] = [
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_TYPE",
    "__MISE_DIFF",
    "FNM_MULTISHELL_PATH",
];
const ANDROID: [&str; 2] = ["ANDROID_HOME", "ANDROID_SDK_ROOT"];
const LOCALE: [&str; 3] = ["LANG", "LC_ALL", "LC_CTYPE"];
/// Taken from the shell where the process has none.
const DESKTOP_IF_UNSET: [&str; 22] = [
    "SSH_AUTH_SOCK",
    "DISPLAY",
    "HOMEBREW_PREFIX",
    "HOMEBREW_CELLAR",
    "HOMEBREW_REPOSITORY",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "WAYLAND_DISPLAY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "JAVA_HOME",
    "PNPM_HOME",
    "AZURE_CONFIG_DIR",
    "GH_CONFIG_DIR",
    "GLAB_CONFIG_DIR",
    "T3CODE_TELEMETRY_ENABLED",
    "DO_NOT_TRACK",
    "T3CODE_FEATURE_FLAGS",
    "T3CODE_RELEASE_BASE_URL",
    "__MISE_DIFF",
];

type Values = HashMap<String, String>;

fn merge_paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> String {
    let mut merged: Vec<&str> = Vec::new();
    for entry in paths.into_iter().flat_map(|path| path.split(':')) {
        if !entry.is_empty() && !merged.contains(&entry) {
            merged.push(entry);
        }
    }
    merged.join(":")
}

/// `listExistingPosixCliDirs`: where command line tools are when no shell said.
fn usual_folders(home: Option<&str>) -> Vec<String> {
    let brew = if cfg!(target_os = "macos") {
        "/opt/homebrew/bin"
    } else {
        "/home/linuxbrew/.linuxbrew/bin"
    };
    let mut folders = vec![brew.to_owned(), "/usr/local/bin".to_owned()];
    folders.extend(home.map(|home| format!("{home}/.local/bin")));
    folders.retain(|folder| std::path::Path::new(folder).is_dir());
    folders
}

/// The variables to change, given what the shell printed and what the process `has`.
fn changes(
    shell: &Values,
    has: impl Fn(&str) -> Option<String>,
    names: &[&'static str],
) -> BTreeMap<String, String> {
    let has = |name: &str| has(name).filter(|value| !value.trim().is_empty());
    let mut changes = BTreeMap::new();
    let own = has("PATH").unwrap_or_default();
    let path = match shell.get("PATH") {
        Some(path) => merge_paths([path.as_str(), &own]),
        None => {
            let folders = usual_folders(has("HOME").as_deref()).join(":");
            merge_paths([own.as_str(), &folders])
        }
    };
    changes.insert("PATH".to_owned(), path);
    let together = |group: &[&str]| group.iter().all(|name| has(name).is_none());
    let (android, locale) = (
        together(&ANDROID),
        cfg!(target_os = "macos") && together(&LOCALE),
    );
    for &name in names {
        let wanted = match name {
            "PATH" => false,
            _ if SHELL_FIRST.contains(&name) => true,
            _ if ANDROID.contains(&name) => android,
            _ if LOCALE.contains(&name) => locale,
            _ => has(name).is_none(),
        };
        if let Some(value) = shell.get(name).filter(|_| wanted) {
            changes.insert(name.to_owned(), value.clone());
        }
    }
    // launchd has no locale; without a UTF-8 one `pbcopy` decodes text as MacRoman.
    if locale && !LOCALE.iter().any(|name| changes.contains_key(*name)) {
        changes.insert("LC_CTYPE".into(), "en_US.UTF-8".into());
    }
    changes.retain(|name, value| has(name).as_ref() != Some(value));
    changes
}

async fn ask(names: &[&'static str]) -> (Values, bool) {
    let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
    let mut timeout = FIRST_TIMEOUT;
    for shell in &login_shell::candidates() {
        match login_shell::ask(shell, &names, timeout).await {
            Answer::Values(values) if values.contains_key("PATH") => {
                return (values, login_shell::user_shells().contains(shell));
            }
            Answer::Values(_) => {
                eprintln!("[server] Failed to read PATH from login shell {shell}.");
            }
            Answer::TimedOut => {
                eprintln!("[server] Timed out reading PATH from login shell {shell}.");
                timeout = TIMEOUT;
            }
        }
    }
    (Values::new(), false)
}

fn own(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Starts this process again with the login shell's `PATH` and the few variables the server
/// needs, unless it already has them. Returns only when there is nothing to do or it failed.
#[cfg(unix)]
pub fn adopt() {
    use std::os::unix::process::CommandExt as _;
    if IS_READY.load(Ordering::Relaxed) {
        return;
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    let (shell, _) = runtime.block_on(ask(&SERVER_NAMES));
    drop(runtime);
    let Ok(program) = std::env::current_exe() else {
        return;
    };
    let mut args = std::env::args_os();
    let mut command = std::process::Command::new(program);
    if let Some(name) = args.next() {
        command.arg0(name);
    }
    if own("HOME").is_none_or(|home| home.trim().is_empty())
        && let Some(home) = login_shell::account_home()
    {
        command.env("HOME", home);
    }
    let error = command
        .arg(READY)
        .args(args)
        .envs(changes(&shell, own, &SERVER_NAMES))
        .exec();
    eprintln!("[server] Could not start again with the login shell's PATH: {error}");
}

#[cfg(not(unix))]
pub fn adopt() {}

/// `t3 __shell-environment`: the same for the desktop app, which starts its server from the last
/// answer and asks again beside it.
pub async fn print() {
    let mut names = vec!["PATH", "DBUS_SESSION_BUS_ADDRESS"];
    names.extend(
        SHELL_FIRST
            .into_iter()
            .filter(|name| *name != "FNM_MULTISHELL_PATH"),
    );
    names.extend(DESKTOP_IF_UNSET);
    names.extend(ANDROID);
    names.extend(LOCALE);
    names.sort_unstable();
    names.dedup();
    let (shell, from_user_shell) = ask(&names).await;
    let answer = json!({
        "environment": changes(&shell, own, &names),
        "answered": shell.contains_key("PATH"),
        "fromUserShell": from_user_shell,
    });
    println!("{answer}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shell_adds_to_the_path_and_fills_only_what_is_missing() {
        let shell: Values = [
            ("PATH", "/home/a/.nvm/bin:/usr/bin"),
            ("__MISE_DIFF", "shell"),
            ("JAVA_HOME", "/shell/java"),
            ("T3CODE_FEATURE_FLAGS", "one"),
            ("ANDROID_HOME", "/shell/sdk"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .into();
        let has = |name: &str| {
            let value = match name {
                "PATH" => "/usr/bin:/opt/bin",
                "__MISE_DIFF" => "own",
                "JAVA_HOME" => "/own/java",
                "ANDROID_SDK_ROOT" => "/own/sdk",
                _ => return None,
            };
            Some(value.to_owned())
        };
        let mut names = SERVER_NAMES.to_vec();
        names.extend(ANDROID);
        let changes = changes(&shell, has, &names);
        let expected = [
            ("PATH", "/home/a/.nvm/bin:/usr/bin:/opt/bin"),
            ("T3CODE_FEATURE_FLAGS", "one"),
            ("__MISE_DIFF", "shell"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        assert_eq!(changes, expected.into());
    }
}
