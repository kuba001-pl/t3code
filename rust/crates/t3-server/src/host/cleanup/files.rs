//! Old browser artifacts, rotated logs, and the provider logs of deleted threads.

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::inspect::{inside, read_names};
use super::rules::DAY_MS;
use super::{Fault, entry, exists};
use crate::SharedState;
use crate::host::assets::store::{hex, safe_thread_segment};
use crate::workspace::paths;

/// `ATTACHMENT_ID_THREAD_SEGMENT_MAX_CHARS`.
const THREAD_SEGMENT_MAX_CHARS: usize = 80;

struct Category {
    kind: &'static str,
    root: String,
    setting: &'static str,
    one: &'static str,
    many: &'static str,
}

#[derive(Default)]
struct Removed {
    files: u64,
    bytes: u64,
}

fn days(settings: &Map<String, Value>, setting: &str) -> Option<i64> {
    settings.get("storageCleanup")?.get(setting)?.as_i64()
}

/// `providerThreadLogPath`, below the logs folder.
fn provider_log(thread_id: &str) -> String {
    // Delegated thread ids share a prefix longer than the segment, so ids that may be cut get a
    // hash.
    let segment = match safe_thread_segment(thread_id) {
        None => "_global".to_owned(),
        Some(segment) if crate::vcs::driver::js_len(thread_id) <= THREAD_SEGMENT_MAX_CHARS => {
            segment
        }
        Some(segment) => {
            let hash = hex(&Sha256::digest(thread_id.as_bytes()));
            format!("{segment}-{}", &hash[..16])
        }
    };
    format!("provider/events.{segment}.log")
}

/// `deletedThreadProviderLogs`: a deleted thread's base provider log is never rotated, so only
/// its tombstone marks it as expired.
async fn deleted_thread_logs(state: &SharedState) -> Result<HashSet<String>, Fault> {
    let rows: Vec<(String, bool)> = state
        .read(|connection| {
            connection
                .prepare(
                    "SELECT thread_id, deleted_at IS NOT NULL
                     FROM orchestration_v2_projection_threads",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .await?;
    let (deleted, live): (Vec<_>, Vec<_>) = rows.into_iter().partition(|(_, deleted)| *deleted);
    // Thread ids that normalize to the same file name keep it while any of them is live.
    let live: HashSet<String> = live.iter().map(|(id, _)| provider_log(id)).collect();
    Ok(deleted
        .iter()
        .map(|(id, _)| provider_log(id))
        .filter(|file| !live.contains(file))
        .collect())
}

/// `cleanFiles`. `removed` also counts what went before a failure.
async fn clean_files(
    state: &SharedState,
    category: &Category,
    limit: i64,
    now: i64,
    removed: &mut Removed,
) -> Result<(), Fault> {
    static ROTATED: OnceLock<Regex> = OnceLock::new();
    let rotated = ROTATED.get_or_init(|| Regex::new(r"\.(?:log|ndjson)\.\d+$").expect("valid"));
    let root = &category.root;
    if !exists(root)? {
        return Ok(());
    }
    let logs = category.kind == "logs";
    let deleted_logs = match logs {
        true => deleted_thread_logs(state).await?,
        false => HashSet::new(),
    };
    let real = |path: &str| {
        std::fs::canonicalize(path)
            .map(|real| real.to_string_lossy().into_owned())
            .map_err(|error| Fault::io(&error, "realPath", path))
    };
    // A symlinked parent (a linked T3 home) is fine; a symlinked folder is not.
    let real_root = real(root)?;
    let parent = real(&paths::dirname(root))?;
    if real_root != paths::join(&[&parent, &paths::basename(root)]) {
        return Ok(());
    }
    // Directories still to visit, with the names left in each.
    let mut visits = vec![(real_root.clone(), read_names(&real_root)?.into_iter())];
    while let Some((directory, names)) = visits.last_mut() {
        let Some(name) = names.next() else {
            visits.pop();
            continue;
        };
        let target = paths::join(&[directory, &name]);
        let info = std::fs::symlink_metadata(&target)
            .map_err(|error| Fault::io(&error, "lstat", &target))?;
        if info.is_symlink() || !inside(&real_root, &target) || real(&target)? != target {
            continue;
        }
        if info.is_dir() {
            if logs {
                let below = read_names(&target)?.into_iter();
                visits.push((target, below));
            }
            continue;
        }
        let expires = !logs
            || rotated.is_match(&name)
            || deleted_logs.contains(&target[real_root.len() + 1..]);
        if !info.is_file()
            || !expires
            || modified_ms(&info).is_none_or(|at| at >= now - limit * DAY_MS)
        {
            continue;
        }
        if days(&state.host.settings.get(), category.setting) != Some(limit) {
            visits.pop();
            continue;
        }
        std::fs::remove_file(&target).map_err(|error| Fault::io(&error, "remove", &target))?;
        removed.files += 1;
        removed.bytes += info.len();
    }
    Ok(())
}

pub fn modified_ms(info: &std::fs::Metadata) -> Option<i64> {
    use std::os::unix::fs::MetadataExt;
    Some(info.mtime() * 1_000 + info.mtime_nsec().div_euclid(1_000_000))
}

/// The browser artifact and log rules of one sweep.
pub async fn clean(
    state: &SharedState,
    settings: &Map<String, Value>,
    now: i64,
    entries: &mut Vec<Value>,
) {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let categories = [
        Category {
            kind: "browser-artifacts",
            root: text(&state.config.state_dir.join("browser-artifacts")),
            setting: "browserArtifactsAfterDays",
            one: "browser artifact",
            many: "browser artifacts",
        },
        Category {
            kind: "logs",
            root: text(&state.config.logs_dir()),
            setting: "logsAfterDays",
            one: "rotated log",
            many: "rotated logs",
        },
    ];
    for category in categories {
        let Some(limit) = days(settings, category.setting) else {
            continue;
        };
        let mut removed = Removed::default();
        let result = clean_files(state, &category, limit, now, &mut removed).await;
        let any = removed.files > 0;
        let (outcome, reason) = match result {
            Err(error) => {
                eprintln!(
                    "storage file cleanup failed for {}: {}",
                    category.kind, error.0
                );
                ("failed", error.0)
            }
            Ok(()) if !any => ("kept", "No expired files".to_owned()),
            Ok(()) => {
                let noun = if removed.files == 1 {
                    category.one
                } else {
                    category.many
                };
                ("removed", format!("Removed {} {noun}", removed.files))
            }
        };
        let mut entry = entry(category.kind, outcome, &reason);
        if any {
            entry["bytes"] = json!(removed.bytes);
            entry["files"] = json!(removed.files);
        }
        entries.push(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_thread_ids_keep_their_own_log() {
        assert_eq!(provider_log("Thread:1"), "provider/events.thread-1.log");
        assert_eq!(provider_log("::"), "provider/events._global.log");
        let (one, two) = ("a".repeat(90), format!("{}b", "a".repeat(89)));
        assert_ne!(provider_log(&one), provider_log(&two));
    }
}
