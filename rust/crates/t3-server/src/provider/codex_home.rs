//! `CodexHomeLayout.ts`: the home an instance runs in, and the shadow home that gives a second
//! account its own sign-in over the shared sessions.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::{Value, json};

use super::acp_flavor::instance_env;
use super::codex::expand_home;
use super::codex_managed::is_managed;
use crate::orchestration::str_field;

const SHARED_DIRECTORIES: [&str; 11] = [
    "sessions",
    "archived_sessions",
    "sqlite",
    "shell_snapshots",
    "worktrees",
    "skills",
    "plugins",
    "cache",
    "logs",
    "mcp-oauth-locks",
    WRITER_LOCKS,
];
const WRITER_LOCKS: &str = "thread-writer-locks";
/// What a shadow home may have made for itself and gives up for the shared one.
const REPLACEABLE: [&str; 3] = ["mcp-oauth-locks", WRITER_LOCKS, ".sqlite-maintenance.lock"];
const SHADOW_LOCAL: [&str; 4] = ["log", "memories", "tmp", ".DS_Store"];

/// The shadow homes set up in this process, with the home each one shares.
static PREPARED: LazyLock<Mutex<HashSet<(PathBuf, PathBuf)>>> = LazyLock::new(Mutex::default);

pub(super) struct Layout {
    pub shared: PathBuf,
    /// The home Codex is told to use; without one it finds its own default.
    pub effective: Option<PathBuf>,
    shadow: bool,
}

impl Layout {
    pub(super) fn of(instance: &Value) -> Self {
        let setting = |name: &str| {
            str_field(&instance["config"], name)
                .filter(|path| !path.trim().is_empty())
                .map(str::to_owned)
        };
        let from_env = || {
            instance_env(instance)
                .into_iter()
                .rev()
                .find(|(name, _)| name == "CODEX_HOME")
                .map(|(_, home)| home)
                .or_else(|| std::env::var("CODEX_HOME").ok())
                .filter(|home| !home.trim().is_empty())
        };
        // A managed Codex goes by its settings alone.
        let home = setting("homePath").or_else(|| from_env().filter(|_| !is_managed(instance)));
        let shared = resolve(home.as_deref().unwrap_or("~/.codex"));
        let shadow = setting("shadowHomePath").map(|path| resolve(path.trim()));
        Self {
            shadow: shadow.is_some(),
            effective: shadow.or_else(|| home.is_some().then(|| shared.clone())),
            shared,
        }
    }

    /// `codexHomeLaunchArgs`: Codex takes its bundled plugins only from under its own home, and
    /// the shared config names the shared one.
    pub(super) fn launch_args(&self) -> Vec<String> {
        let Some(home) = self.effective.as_ref().filter(|_| self.shadow) else {
            return Vec::new();
        };
        let source = home.join(".tmp/bundled-marketplaces/openai-bundled");
        vec![
            "-c".to_owned(),
            format!(
                "marketplaces.openai-bundled.source={}",
                json!(source.to_string_lossy())
            ),
        ]
    }
}

fn resolve(path: &str) -> PathBuf {
    let path = expand_home(path);
    let absolute = std::path::absolute(&path).unwrap_or_else(|_| PathBuf::from(&path));
    let mut resolved = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    resolved
}

/// Why an instance cannot run for want of its shadow home, which this sets up.
pub(crate) fn blocked(instance: &Value) -> Option<String> {
    if is_managed(instance) {
        return None;
    }
    let layout = Layout::of(instance);
    let shadow = layout.effective.filter(|_| layout.shadow)?;
    let homes = (layout.shared, shadow);
    if super::lock(&PREPARED).contains(&homes) {
        return None;
    }
    match materialize(&homes.0, &homes.1) {
        Ok(()) => {
            super::lock(&PREPARED).insert(homes);
            None
        }
        Err(detail) => Some(format!(
            "Driver 'codex' failed to create instance: {detail}"
        )),
    }
}

/// `resolveManagedCodexHomeLayout`: the shared home, and the one over it that every managed
/// instance but the first runs in.
pub(super) fn managed(
    state_dir: &Path,
    instance_id: &str,
    entry: &Value,
) -> (PathBuf, Option<PathBuf>) {
    let layout = Layout::of(entry);
    let shadow = layout.effective.filter(|_| layout.shadow).or_else(|| {
        let own = state_dir.join("providers/codex").join(instance_id);
        (instance_id != "codex").then(|| own.join("shadow"))
    });
    (layout.shared, shadow)
}

/// Sets up the home of a managed instance.
pub(super) fn prepare_managed(
    state_dir: &Path,
    instance_id: &str,
    entry: &Value,
) -> Result<PathBuf, String> {
    let (shared, shadow) = managed(state_dir, instance_id, entry);
    let Some(shadow) = shadow else {
        return Ok(shared);
    };
    materialize(&shared, &shadow)?;
    Ok(shadow)
}

fn is_private(name: &str) -> bool {
    matches!(name, "auth.json" | "auth.lock" | "models_cache.json")
        || name
            .strip_prefix("models_cache.")
            .and_then(|rest| rest.strip_suffix(".json"))
            .is_some_and(|originator| !originator.is_empty() && !originator.contains('.'))
}

fn failed(operation: &str, path: &Path) -> String {
    let path = path.display();
    format!("Codex shadow home filesystem operation '{operation}' failed for '{path}'.")
}

enum Link {
    Missing,
    NotSymlink,
    To(PathBuf),
}

fn read_link(path: &Path) -> Result<Link, String> {
    match std::fs::read_link(path) {
        Ok(target) => Ok(Link::To(target)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Link::Missing),
        Err(error) if error.kind() == ErrorKind::InvalidInput => Ok(Link::NotSymlink),
        Err(_) => Err(failed("readLink", path)),
    }
}

fn entry_names(dir: &Path) -> Result<Vec<String>, String> {
    let read = || -> std::io::Result<Vec<String>> {
        std::fs::read_dir(dir)?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect()
    };
    let mut names = read().map_err(|_| failed("readDirectory", dir))?;
    names.sort();
    Ok(names)
}

/// `materializeCodexShadowHome`.
fn materialize(shared: &Path, shadow: &Path) -> Result<(), String> {
    if shared == shadow {
        return Err(format!(
            "Codex shadow home path '{}' must be different from the shared home path '{}'.",
            shadow.display(),
            shared.display()
        ));
    }
    let directories = SHARED_DIRECTORIES.iter().map(|name| shared.join(name));
    for dir in directories.chain([shared.to_owned(), shadow.to_owned()]) {
        std::fs::create_dir_all(&dir).map_err(|_| failed("makeDirectory", &dir))?;
    }
    let mut entries: Vec<String> = SHARED_DIRECTORIES.map(str::to_owned).to_vec();
    for name in entry_names(shared)? {
        if !is_private(&name) && !SHADOW_LOCAL.contains(&name.as_str()) && !entries.contains(&name)
        {
            entries.push(name);
        }
    }
    for name in entry_names(shadow)? {
        let path = shadow.join(&name);
        if name != "auth.json" && is_private(&name) && matches!(read_link(&path)?, Link::To(_)) {
            std::fs::remove_file(&path).map_err(|_| failed("remove", &path))?;
        }
    }
    for name in &entries {
        share(name, &shared.join(name), &shadow.join(name))?;
    }
    let auth = shadow.join("auth.json");
    if matches!(read_link(&auth)?, Link::To(_)) {
        return Err(format!(
            "Codex shadow home private entry 'auth.json' at '{}' must be a real file, not a symlink.",
            auth.display()
        ));
    }
    Ok(())
}

/// `ensureSymlink`.
fn share(name: &str, target: &Path, link: &Path) -> Result<(), String> {
    match read_link(link)? {
        Link::Missing => {}
        Link::To(current) => {
            let base = link.parent().unwrap_or(link);
            if resolve(&base.join(current).to_string_lossy()) == target {
                return Ok(());
            }
            std::fs::remove_file(link).map_err(|_| failed("remove", link))?;
        }
        Link::NotSymlink if !REPLACEABLE.contains(&name) => {
            return Err(format!(
                "Cannot create Codex shadow home entry '{name}' because '{}' already exists and is not a symlink.",
                link.display()
            ));
        }
        Link::NotSymlink => {
            // A lock left here may still guard a live writer, so the directory stays until a
            // later start finds none.
            if name == WRITER_LOCKS
                && entry_names(link)?
                    .iter()
                    .any(|lock| lock.ends_with(".lock") && lock != ".coordination.lock")
            {
                eprintln!(
                    "provider: {} still has thread writer locks; it is shared on a later start",
                    link.display()
                );
                return Ok(());
            }
            let removed = if link.is_dir() {
                std::fs::remove_dir_all(link)
            } else {
                std::fs::remove_file(link)
            };
            removed.map_err(|_| failed("remove", link))?;
        }
    }
    std::os::unix::fs::symlink(target, link).map_err(|_| {
        format!(
            "Codex shadow home filesystem operation 'symlink' failed for '{}' to '{}'.",
            link.display(),
            target.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shadow_home_shares_all_but_the_sign_in() {
        let root = tempfile::tempdir().unwrap();
        let (shared, shadow) = (root.path().join("shared"), root.path().join("shadow"));
        for dir in [shared.join("tmp"), shadow.join(WRITER_LOCKS)] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for file in ["auth.json", "models_cache.t3.json", "config.toml"] {
            std::fs::write(shared.join(file), "shared").unwrap();
        }
        std::fs::write(shadow.join("auth.json"), "own").unwrap();
        std::fs::write(shadow.join(WRITER_LOCKS).join("a.lock"), "").unwrap();
        std::os::unix::fs::symlink(root.path(), shadow.join("skills")).unwrap();

        materialize(&shared, &shadow).unwrap();
        let link = |name: &str| std::fs::read_link(shadow.join(name)).ok();
        for name in ["config.toml", "sessions", "skills"] {
            assert_eq!(link(name), Some(shared.join(name)), "{name}");
        }
        for name in ["models_cache.t3.json", "tmp"] {
            assert!(!shadow.join(name).exists(), "{name}");
        }
        assert_eq!(std::fs::read(shadow.join("auth.json")).unwrap(), b"own");
        assert_eq!(link(WRITER_LOCKS), None, "a live writer keeps its lock");

        std::fs::remove_file(shadow.join("config.toml")).unwrap();
        std::fs::write(shadow.join("config.toml"), "own").unwrap();
        assert!(materialize(&shared, &shadow).is_err());
        assert_eq!(std::fs::read(shadow.join("config.toml")).unwrap(), b"own");
    }
}
