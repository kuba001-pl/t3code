//! What the login shell adds to the server's environment. The server starts from the last answer
//! and the shell is asked again beside it, so a slow profile does not hold the window up
//! (`DesktopShellEnvironment.ts`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// `shell_environment::PREPARED` in `t3-server`: tells it not to ask the shell itself.
const PREPARED: &str = "T3CODE_SHELL_ENVIRONMENT_PREPARED";
const COMMAND: &str = "__shell-environment";

/// What stays the same from one start to the next; anything else is only good for one session.
const KEPT: [&str; 13] = [
    "PATH",
    "__MISE_DIFF",
    "HOMEBREW_PREFIX",
    "HOMEBREW_CELLAR",
    "HOMEBREW_REPOSITORY",
    "JAVA_HOME",
    "PNPM_HOME",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "T3CODE_TELEMETRY_ENABLED",
    "DO_NOT_TRACK",
    "T3CODE_FEATURE_FLAGS",
];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellEnvironment {
    environment: BTreeMap<String, String>,
    /// The user's own shell answered, not one standing in for it.
    #[serde(default)]
    from_user_shell: bool,
}

#[derive(Deserialize)]
struct Printed {
    answered: bool,
    #[serde(flatten)]
    shell: ShellEnvironment,
}

#[derive(Serialize, Deserialize)]
struct Cache {
    /// The shell and home it is about.
    key: [String; 3],
    #[serde(flatten)]
    shell: ShellEnvironment,
}

fn key() -> [String; 3] {
    ["HOME", "SHELL", "ZDOTDIR"].map(|name| std::env::var(name).unwrap_or_default())
}

fn path(state: &Path) -> PathBuf {
    state.join("native-shell-environment.json")
}

impl ShellEnvironment {
    pub fn cached(state: &Path) -> Option<Self> {
        let cache: Cache = serde_json::from_slice(&std::fs::read(path(state)).ok()?).ok()?;
        (cache.key == key()).then_some(cache.shell)
    }

    /// Asks the login shell, by way of the server's executable.
    pub async fn read(program: PathBuf, cwd: PathBuf) -> Option<Self> {
        let printed = tokio::process::Command::new(program)
            .arg(COMMAND)
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .ok()?;
        let printed: Printed = serde_json::from_slice(&printed.stdout).ok()?;
        printed.answered.then_some(printed.shell)
    }

    fn kept(&self) -> impl Iterator<Item = (&String, &String)> {
        let environment = self.environment.iter();
        environment.filter(|(name, _)| KEPT.contains(&name.as_str()))
    }

    /// What was just read, unless only a stand-in answered where the user's own shell had before.
    pub fn renewed(old: Option<&Self>, new: Self) -> Self {
        match old {
            Some(old) if old.from_user_shell && !new.from_user_shell => old.clone(),
            _ => new,
        }
    }

    /// Whether a server started with `self` has to start again to see `new`.
    pub fn is_outdated_by(&self, new: &Self) -> bool {
        !self.kept().eq(new.kept())
            || new
                .environment
                .keys()
                .any(|name| !self.environment.contains_key(name))
    }

    pub fn save(&self, state: &Path) {
        let kept = self
            .kept()
            .map(|(name, value)| (name.clone(), value.clone()));
        let cache = Cache {
            key: key(),
            shell: Self {
                environment: kept.collect(),
                from_user_shell: self.from_user_shell,
            },
        };
        let saved = serde_json::to_vec(&cache)
            .map_err(std::io::Error::from)
            .and_then(|text| crate::credentials::write_private(&path(state), &text));
        if let Err(error) = saved {
            eprintln!("could not keep the shell environment: {error}");
        }
    }

    pub fn apply(&self, command: &mut tokio::process::Command) {
        command.envs(&self.environment).env(PREPARED, "1");
    }
}
