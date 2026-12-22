//! Git deletes a checkout before its metadata under `<repository>/.git/worktrees`. When the
//! metadata then cannot be deleted, no checkout is left for a sweep to find and Git may no longer
//! list the worktree, so the leftover is written down here and retried until it is gone.

use std::path::PathBuf;

use serde_json::{Value, json};

use super::inspect::worktree_admin_dir;
use super::{Fault, exists};
use crate::config::ServerConfig;
use crate::workspace::paths;

pub fn record_path(config: &ServerConfig) -> PathBuf {
    config.state_dir.join("storage-cleanup-leftovers.json")
}

/// Only a missing file is empty: an unreadable one may hold records a write would replace.
fn read(config: &ServerConfig) -> Result<Vec<Value>, Fault> {
    let path = record_path(config);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Fault::io(&error, "readFile", &path.to_string_lossy())),
    };
    let records: Vec<Value> =
        serde_json::from_str(&text).map_err(|error| Fault(error.to_string()))?;
    let known = |record: &Value| {
        let entry = &record["entry"];
        record["adminDir"].is_string()
            && matches!(
                entry["kind"].as_str(),
                Some("worktree" | "browser-artifacts" | "logs")
            )
            && matches!(
                entry["outcome"].as_str(),
                Some("removed" | "kept" | "failed")
            )
            && entry["reason"].is_string()
    };
    match records.iter().all(known) {
        true => Ok(records),
        false => Err(Fault("The record has an unknown shape.".into())),
    }
}

fn write(config: &ServerConfig, leftovers: &[Value]) -> std::io::Result<()> {
    let path = record_path(config);
    if leftovers.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    let text = serde_json::to_string_pretty(leftovers).map_err(std::io::Error::other)?;
    crate::ownership::write_atomically(&path, format!("{text}\n").as_bytes())
}

/// Whether something is there; a doubt counts as yes.
fn may_exist(path: &str) -> bool {
    exists(path).unwrap_or(true)
}

/// `noteLeftover`, after a removal failed.
pub fn note(config: &ServerConfig, admin_dir: &str, entry: &Value) {
    let worktree = entry["path"].as_str().unwrap_or_default();
    // A removal Git refused keeps its checkout, and the next sweep looks at it again.
    if paths::basename(&paths::dirname(admin_dir)) != "worktrees"
        || may_exist(worktree)
        || !may_exist(admin_dir)
    {
        return;
    }
    let noted = read(config).and_then(|mut leftovers| {
        leftovers.retain(|leftover| leftover["adminDir"] != admin_dir);
        leftovers.push(json!({"adminDir": admin_dir, "entry": entry}));
        write(config, &leftovers).map_err(|error| Fault(error.to_string()))
    });
    if let Err(error) = noted {
        eprintln!(
            "storage cleanup could not record leftover git metadata: {}",
            error.0
        );
    }
}

/// `removeLeftover`: `false` when another worktree took the name since.
async fn remove(admin_dir: &str) -> Result<bool, Fault> {
    if let Ok(gitdir) = std::fs::read_to_string(PathBuf::from(admin_dir).join("gitdir")) {
        let git_file = paths::resolve(&[admin_dir, gitdir.trim()]);
        if exists(&git_file)? {
            let current = worktree_admin_dir(&paths::dirname(&git_file)).await?;
            let real = |path: &str| {
                std::fs::canonicalize(path).map_err(|error| Fault::io(&error, "realPath", path))
            };
            if real(&current)? == real(admin_dir)? {
                return Ok(false);
            }
        }
    }
    std::fs::remove_dir_all(admin_dir).map_err(|error| Fault::io(&error, "remove", admin_dir))?;
    Ok(true)
}

/// `retryLeftovers`.
pub async fn retry(config: &ServerConfig, entries: &mut Vec<Value>) -> Result<(), Fault> {
    let leftovers = read(config)?;
    let mut remaining = Vec::new();
    for leftover in &leftovers {
        let admin_dir = leftover["adminDir"].as_str().unwrap_or_default();
        if !may_exist(admin_dir) {
            continue;
        }
        let mut entry = leftover["entry"].clone();
        match remove(admin_dir).await {
            Ok(false) => {}
            Ok(true) => {
                entry["outcome"] = json!("removed");
                entry["reason"] = json!("Deleted git metadata an earlier cleanup left behind");
                entries.push(entry);
            }
            Err(error) => {
                remaining.push(leftover.clone());
                entry["outcome"] = json!("failed");
                entry["reason"] = json!(format!(
                    "Git metadata at {admin_dir} could not be deleted: {}",
                    error.0
                ));
                entries.push(entry);
            }
        }
    }
    if remaining.len() != leftovers.len()
        && let Err(error) = write(config, &remaining)
    {
        eprintln!("storage cleanup could not update leftover git metadata: {error}");
    }
    Ok(())
}
