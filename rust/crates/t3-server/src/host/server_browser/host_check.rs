//! `PreviewBrowserHost` (`apps/server/src/preview/PreviewBrowserHost.ts`): what a Linux host lacks
//! to run the browser, and `t3 browser setup`, which adds it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use super::failure::Failure;
use crate::browser::Error;
use crate::workspace::editor::which;

const SETUP: &str = "browser setup";
const NO_SANDBOX: &str = "No usable sandbox";
/// What the browser prints itself when started sandboxed as root.
const ROOT_SANDBOX: &str = "Running as root without --no-sandbox";
/// Set on Ubuntu 23.10+: unprivileged user namespaces need an AppArmor profile.
const USERNS_RESTRICTION: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";
const PROFILE_PATH: &str = "/etc/apparmor.d/t3-chrome-headless-shell";

/// Matches Ubuntu's Chrome profile; unconfined adds nothing beyond userns.
const PROFILE: &str = "# Written by `t3 browser setup`: lets T3 Code's headless browser use Chrome's sandbox.
abi <abi/4.0>,
include <tunables/global>

profile t3-chrome-headless-shell /**/tools/chrome-headless-shell/*/*/chrome-headless-shell flags=(unconfined) {
  userns,

  include if exists <local/t3-chrome-headless-shell>
}
";

/// Ubuntu 24.04 and Debian 13 use some t64 library names; the first apt offers is taken.
const DEBIAN_PACKAGES: [&[&str]; 17] = [
    &["libnss3"],
    &["libglib2.0-0t64", "libglib2.0-0"],
    &["libatk1.0-0t64", "libatk1.0-0"],
    &["libatk-bridge2.0-0t64", "libatk-bridge2.0-0"],
    &["libatspi2.0-0t64", "libatspi2.0-0"],
    &["libdbus-1-3"],
    &["libx11-6"],
    &["libxcb1"],
    &["libxcomposite1"],
    &["libxdamage1"],
    &["libxext6"],
    &["libxfixes3"],
    &["libxrandr2"],
    &["libxkbcommon0"],
    &["libgbm1"],
    &["libasound2t64", "libasound2"],
    &["libexpat1"],
];
const FONT_PACKAGES: [&str; 2] = ["fontconfig", "fonts-liberation"];

const ROOT: &str = "T3 server is running as root; Chrome's sandbox cannot start. Run T3 as a \
nonroot user. Otherwise set `T3CODE_SERVER_BROWSER_SANDBOX=0` in the T3 server's environment and \
restart the server; this disables Chrome's sandbox. Manual: `T3CODE_SERVER_BROWSER_SANDBOX=0 t3 \
serve`. Systemd: add `Environment=T3CODE_SERVER_BROWSER_SANDBOX=0` under `[Service]`, reload \
systemd, then restart the service. `t3 browser setup` cannot fix root sandboxing.";

fn is_root() -> bool {
    #[cfg(unix)]
    return rustix::process::getuid().is_root();
    #[cfg(not(unix))]
    false
}

/// Why the browser did not start, when the host is to blame.
pub async fn diagnose(executable: &Path, error: Error, setup_command: String) -> Failure {
    let no_sandbox = error.message.contains(NO_SANDBOX);
    if error.message.contains(ROOT_SANDBOX) || (no_sandbox && is_root()) {
        return Failure::HostSetup {
            need: "root",
            command: String::new(),
            message: ROOT.into(),
        };
    }
    if no_sandbox {
        let message = format!(
            "This host blocks the sandbox T3's browser runs in (AppArmor on Ubuntu 23.10+). Run \
             `{setup_command}` on the host once to allow it, then try again."
        );
        return Failure::HostSetup {
            need: "sandbox",
            command: setup_command,
            message,
        };
    }
    let libraries = if cfg!(target_os = "linux") {
        missing_libraries(executable).await
    } else {
        Vec::new()
    };
    if libraries.is_empty() {
        return Failure::Browser(error);
    }
    let message = format!(
        "This host is missing libraries T3's browser needs ({}). Run `{setup_command}` on the \
         host to install them, then try again.",
        libraries.join(", ")
    );
    Failure::HostSetup {
        need: "libraries",
        command: setup_command,
        message,
    }
}

/// What the command printed on both streams, or nothing when it failed to start or took too long.
async fn output(command: &mut tokio::process::Command) -> (String, String) {
    let run = command.stdin(Stdio::null()).kill_on_drop(true).output();
    match tokio::time::timeout(Duration::from_secs(5), run).await {
        Ok(Ok(output)) => (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ),
        _ => Default::default(),
    }
}

/// Found with `--version`; `ldd` can report misses that `NixOS`'s nix-ld provides.
async fn missing_libraries(executable: &Path) -> Vec<String> {
    static MISSING: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^\s*(\S+) => not found$").expect("valid pattern"));
    static LOADER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"error while loading shared libraries: ([^:\s]+)").expect("valid pattern")
    });
    let (out, err) = output(tokio::process::Command::new(executable).arg("--version")).await;
    let printed = out + &err;
    let Some(first) = LOADER.captures(&printed) else {
        return Vec::new();
    };
    let (listed, _) = output(tokio::process::Command::new("ldd").arg(executable)).await;
    let listed: Vec<String> = MISSING
        .captures_iter(&listed)
        .map(|found| found[1].to_owned())
        .collect();
    if listed.is_empty() {
        vec![first[1].to_owned()]
    } else {
        listed
    }
}

const ROOT_PATH: [&str; 6] = [
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

fn shell_word(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if plain {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

/// `resolveRootCliCommand` for this binary. `sudo` resets PATH, so a `t3` found through a user's
/// PATH carries it along; an absolute launcher needs none.
pub fn setup_command(base_dir: Option<&Path>) -> String {
    let own = std::env::current_exe().unwrap_or_default();
    let shim = std::env::var("T3CODE_CLI_PATH")
        .ok()
        .map(|shim| PathBuf::from(shim.trim()))
        .filter(|shim| !shim.as_os_str().is_empty());
    let search = std::env::var("PATH").unwrap_or_default();
    root_command(
        &own,
        shim.as_deref(),
        which("t3").as_deref(),
        &search,
        base_dir,
    )
}

fn root_command(
    own: &Path,
    shim: Option<&Path>,
    on_path: Option<&str>,
    search: &str,
    base_dir: Option<&Path>,
) -> String {
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    let args = base_dir.map_or_else(String::new, |base| {
        format!(" --base-dir {}", shell_word(&base.display().to_string()))
    });
    let in_system = |path: &Path| {
        ROOT_PATH
            .iter()
            .any(|folder| path.parent() == Some(Path::new(folder)))
    };
    let system = ROOT_PATH.iter().any(|folder| own.starts_with(folder));
    let same = on_path.filter(|on_path| {
        let known = match shim {
            Some(shim) => real(shim),
            None => real(own).or_else(|| Some(own.to_owned())),
        };
        known.is_none() || known == real(Path::new(on_path))
    });
    let Some(on_path) = same else {
        let launcher = shim.filter(|shim| shim.exists()).unwrap_or(own);
        return format!(
            "sudo {} {SETUP}{args}",
            shell_word(&launcher.display().to_string())
        );
    };
    let depends_on_folder =
        !search.is_empty() && search.split(':').any(|entry| !entry.starts_with('/'));
    let program = if depends_on_folder || (system && !in_system(Path::new(on_path))) {
        let absolute = std::path::absolute(on_path).unwrap_or_else(|_| on_path.into());
        shell_word(&absolute.display().to_string())
    } else {
        "t3".to_owned()
    };
    if system {
        format!("sudo {program} {SETUP}{args}")
    } else {
        format!("sudo env \"PATH=$PATH\" {program} {SETUP}{args}")
    }
}

async fn step(step: &str, command: &str, args: &[&str]) -> Result<(), String> {
    let status = tokio::process::Command::new(command)
        .args(args)
        .status()
        .await
        .map_err(|error| format!("Could not {step}: {error}"))?;
    if status.success() {
        return Ok(());
    }
    let code = status
        .code()
        .map_or_else(|| "a signal".to_owned(), |code| code.to_string());
    Err(format!("Could not {step}: {command} exited with {code}"))
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Under sudo, an unspecified home is the invoking user's `~/.t3`.
async fn setup_base_dir(explicit: Option<String>) -> Result<PathBuf, String> {
    let chosen = explicit.or_else(|| env("T3CODE_HOME"));
    if chosen.is_none()
        && let Some(user) = env("SUDO_USER")
    {
        let (entry, _) =
            output(tokio::process::Command::new("getent").args(["passwd", &user])).await;
        if let Some(home) = entry
            .trim()
            .split(':')
            .nth(5)
            .filter(|home| !home.is_empty())
        {
            return Ok(Path::new(home).join(".t3"));
        }
    }
    crate::config::ServerConfig::base_dir_from(chosen).map_err(|error| error.to_string())
}

async fn apt_offers(name: &str) -> bool {
    let (policy, _) = output(
        tokio::process::Command::new("apt-cache")
            .args(["policy", name])
            .env("LC_ALL", "C"),
    )
    .await;
    policy
        .split_once("Candidate:")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|candidate| candidate != "(none)")
}

fn installed_browser(base_dir: &Path) -> Option<PathBuf> {
    let folders = |path: &Path| -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .filter_map(|entry| Some(entry.ok()?.path()))
            .collect();
        found.sort();
        found
    };
    folders(&base_dir.join("tools/chrome-headless-shell"))
        .iter()
        .flat_map(|platform| folders(platform))
        .map(|version| version.join("chrome-headless-shell"))
        .find(|executable| executable.exists())
}

/// Chrome starts without fonts, but pages then render no text. Without fontconfig there is no
/// `fc-match` at all, which counts as no font.
async fn font_available() -> bool {
    let (font, _) =
        output(tokio::process::Command::new("fc-match").args(["--format=%{file}", "sans-serif"]))
            .await;
    !font.trim().is_empty()
}

fn userns_restricted() -> bool {
    std::fs::read_to_string(USERNS_RESTRICTION).is_ok_and(|restricted| restricted.trim() == "1")
}

pub fn sandbox_blocked() -> bool {
    userns_restricted() && !Path::new(PROFILE_PATH).exists()
}

/// `t3 browser setup`
pub async fn setup(base_dir: Option<String>) -> Result<(), String> {
    if !cfg!(target_os = "linux") {
        println!("Nothing to set up: T3's browser runs as is on this system.");
        return Ok(());
    }
    let root = is_root();
    let named = base_dir.is_some() || env("T3CODE_HOME").is_some();
    let base_dir = setup_base_dir(base_dir).await?;
    // sudo resets the environment, so a chosen home has to be on the command line.
    let command = setup_command(named.then_some(base_dir.as_path()));
    // Root, unless sudo came from another user, is likely the server's own account.
    let root_warning = (root
        && env("SUDO_USER").is_none_or(|user| user == "root")
        && !super::contexts::sandbox_disabled())
    .then_some(ROOT);
    let restricted = userns_restricted();
    let on_disk = Path::new(PROFILE_PATH).exists();
    // The kernel can lack a profile that is on disk, as on a host restored from an image, and only
    // root can read the loaded list, so root reloads it on every run.
    let needs_profile = restricted && (root || !on_disk);
    let browser = installed_browser(&base_dir);
    let missing = match &browser {
        Some(browser) => missing_libraries(browser).await,
        None => Vec::new(),
    };
    let needs_fonts = !font_available().await;

    if !needs_profile && missing.is_empty() && !needs_fonts {
        if let Some(warning) = root_warning {
            println!("{warning}");
            return Ok(());
        }
        let hint = if restricted && !root {
            format!(
                "\nIf the browser still reports a blocked sandbox, the AppArmor profile at \
                 {PROFILE_PATH} is not loaded. To load it, run:\n\n  {command}\n"
            )
        } else {
            String::new()
        };
        let ready = if browser.is_some() {
            "This host is ready for T3's browser."
        } else {
            "Chrome's sandbox is allowed here. T3's browser installs on first use; if it then \
             reports missing libraries, run this again."
        };
        println!("{ready}{hint}");
        return Ok(());
    }

    let missing_names = missing.join(", ");
    if !root {
        if needs_profile {
            println!(
                "This host blocks the sandbox T3's browser runs in. Setup installs an AppArmor \
                 profile at {PROFILE_PATH} that allows it."
            );
        }
        if !missing.is_empty() {
            println!("T3's browser is missing {missing_names}; setup installs them.");
        }
        if needs_fonts {
            println!("T3's browser needs fontconfig and system fonts; setup installs them.");
        }
        println!("\nThis needs root. Run:\n\n  {command}\n");
        return Ok(());
    }

    if needs_profile {
        // An existing profile may carry an administrator's edits, so it is reloaded as is.
        if !on_disk {
            std::fs::write(PROFILE_PATH, PROFILE)
                .map_err(|error| format!("Could not write {PROFILE_PATH}: {error}"))?;
        }
        step(
            "load the AppArmor profile",
            "apparmor_parser",
            &["-r", PROFILE_PATH],
        )
        .await?;
        let done = if on_disk {
            "Reloaded"
        } else {
            "Wrote and loaded"
        };
        println!(
            "{done} the AppArmor profile at {PROFILE_PATH} that allows Chrome's sandbox for T3's \
             browser."
        );
    }
    if missing.is_empty() && !needs_fonts {
        println!(
            "{}",
            root_warning.unwrap_or("This host is ready for T3's browser.")
        );
        return Ok(());
    }
    if !Path::new("/usr/bin/apt-get").exists() {
        if !missing.is_empty() {
            println!(
                "T3's browser is missing {missing_names}. Install them with your package manager, \
                 then run this again."
            );
        }
        if needs_fonts {
            println!(
                "T3's browser needs fontconfig and system fonts. Install them with your package \
                 manager, then run this again."
            );
        }
        return Ok(());
    }
    step("refresh the package lists", "apt-get", &["update"]).await?;
    let install = ["install", "-y", "--no-install-recommends"];
    if !missing.is_empty() {
        let mut args = install.to_vec();
        for names in DEBIAN_PACKAGES {
            let mut chosen = names[0];
            for name in names {
                if apt_offers(name).await {
                    chosen = name;
                    break;
                }
            }
            args.push(chosen);
        }
        step("install the browser's libraries", "apt-get", &args).await?;
        println!("Installed the browser's libraries.");
    }
    if needs_fonts {
        let args = [install.as_slice(), &FONT_PACKAGES].concat();
        step("install the browser's fonts", "apt-get", &args).await?;
        if !font_available().await {
            println!(
                "Font packages are installed, but Fontconfig still finds no system font. Check its \
                 configuration and run setup again."
            );
            return Ok(());
        }
        println!(
            "Installed the browser's fonts. Restart the T3 server if browser tabs were already \
             open."
        );
    }
    println!(
        "{}",
        root_warning.unwrap_or("This host is ready for T3's browser.")
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setup_command_reaches_this_binary_through_sudo() {
        let home = tempfile::tempdir().unwrap();
        let own = home.path().join("t3");
        std::fs::write(&own, "").unwrap();
        let text = own.display().to_string();
        let base = Path::new("/srv/my t3");
        let command = |on_path, search| root_command(&own, None, on_path, search, Some(base));
        assert_eq!(
            command(None, "/usr/bin"),
            format!("sudo {text} browser setup --base-dir '/srv/my t3'")
        );
        assert_eq!(
            command(Some(&text), "/usr/bin"),
            "sudo env \"PATH=$PATH\" t3 browser setup --base-dir '/srv/my t3'"
        );
        assert_eq!(
            command(Some(&text), ".:/usr/bin"),
            format!("sudo env \"PATH=$PATH\" {text} browser setup --base-dir '/srv/my t3'")
        );
    }
}
