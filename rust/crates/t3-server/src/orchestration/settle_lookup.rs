//! The pull request a thread without links settles by: the one its branch has, read from its host
//! (`pullRequestFor` in `ThreadSettlementService.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use serde_json::{Value, json};

use super::str_field;
use crate::SharedState;
use crate::forge::pr_reads::{Ref, SummaryOptions, summary_with};
use crate::forge::pr_sync::{link_key, visible};
use crate::forge::pull_requests::project_rows;
use crate::forge::thread_branch_prs::{Rechecks, matches_project};
use crate::time::{now_ms, parse_iso};
use crate::vcs::status_pr::branch_pull_request;

/// A pull request nothing happened to for this long is read less often.
const QUIET_AFTER_MS: i64 = 30 * 60 * 1_000;
const QUIET_READ_MS: i64 = 5 * 60 * 1_000;

#[derive(Default)]
struct Held {
    /// When a quiet open pull request was read last.
    quiet: HashMap<String, i64>,
    /// When something last happened to pull requests here. A host can finish a merge minutes
    /// later, so for a while none of them counts as quiet.
    quiet_paused_at: Option<i64>,
    rechecks: Option<Rechecks>,
    /// Threads whose agent merged or closed a pull request in a shell, which sends no event.
    shell_closed: HashSet<String>,
}

static HELD: Mutex<Option<Held>> = Mutex::new(None);

fn with_held<T>(change: impl FnOnce(&mut Held) -> T) -> T {
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    change(held.get_or_insert_default())
}

/// The next lookup of this thread reads the host past every cache.
pub fn note_shell_close(thread_id: &str) {
    with_held(|held| held.shell_closed.insert(thread_id.to_owned()));
}

/// `pauseQuietReads`.
pub fn pause_quiet_reads() {
    with_held(|held| {
        held.quiet_paused_at = Some(now_ms());
        held.quiet.clear();
    });
}

/// `PullRequestMergeEvent`: a merge from here that its host confirmed.
#[derive(Clone)]
pub struct Merge {
    pub project_id: String,
    pub repository: String,
    pub number: u64,
    pub merged_at: String,
}

impl Merge {
    fn is_of(&self, reference: &Value) -> bool {
        str_field(reference, "projectId") == Some(&self.project_id)
            && reference["number"].as_u64() == Some(self.number)
            && str_field(reference, "repository").is_some_and(|repository| {
                repository.to_lowercase() == self.repository.to_lowercase()
            })
    }
}

fn reference_of(thread: &Value) -> Option<&Value> {
    ["linkedPullRequest", "branchPullRequest"]
        .iter()
        .map(|key| &thread[*key])
        .find(|reference| reference.is_object())
}

pub fn has_no_links(thread: &Value) -> bool {
    visible(thread).is_empty()
}

/// Whether a lookup could still settle this thread.
pub fn needs_one(thread: &Value) -> bool {
    has_no_links(thread) && (!thread["branch"].is_null() || reference_of(thread).is_some())
}

/// The branches a sweep of every thread looks up now: those that had a pull request, and a few of
/// the others that are due.
pub fn due_branches(threads: &[(&Value, i64)]) -> HashSet<String> {
    let branches: Vec<(String, i64)> = threads
        .iter()
        .filter(|(thread, _)| reference_of(thread).is_none())
        .map(|(thread, activity_at)| (branch_key(thread), *activity_at))
        .collect();
    with_held(|held| {
        let rechecks = held.rechecks.get_or_insert_default();
        rechecks.retain(|key| branches.iter().any(|(branch, _)| branch == key));
        rechecks.select(now_ms(), &branches)
    })
}

pub fn branch_key(thread: &Value) -> String {
    json!([
        thread["projectId"],
        thread["worktreePath"],
        thread["branch"]
    ])
    .to_string()
}

/// The pull requests some thread is linked to. One without a link of its own does not settle by
/// another thread's.
pub async fn linked_keys(state: &SharedState) -> HashSet<String> {
    let threads = state
        .read(|connection| {
            connection
                .prepare(
                    "SELECT payload_json FROM orchestration_v2_projection_threads
                     WHERE deleted_at IS NULL
                       AND json_array_length(payload_json, '$.pullRequests') > 0",
                )?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .unwrap_or_default();
    threads
        .iter()
        .filter_map(|thread| serde_json::from_str::<Value>(thread).ok())
        .flat_map(|thread| visible(&thread))
        .map(|link| link_key(&link))
        .collect()
}

fn key_of_reference(reference: &Value) -> String {
    let links = super::shell::thread_pull_requests(&json!({ "linkedPullRequest": reference }));
    link_key(&links[0])
}

fn is_owned(found: &Value, linked: &HashSet<String>) -> bool {
    let key = found["repositoryKey"]
        .as_str()
        .and_then(|key| key.split_once('/'))
        .map(|(host, repository)| {
            let number = &found["number"];
            link_key(&json!({"host": host, "repository": repository, "number": number}))
        });
    found["state"] != "open" && key.is_some_and(|key| linked.contains(&key))
}

struct Checkout {
    root: String,
    cwd: String,
}

async fn checkout(state: &SharedState, thread: &Value) -> Option<Checkout> {
    let project = str_field(thread, "projectId")?.to_owned();
    let rows = project_rows(state, Some(&[project])).await;
    let root = rows.into_iter().next()?.workspace_root;
    // A worktree's folder can outlive its checkout.
    let worktree = str_field(thread, "worktreePath").filter(|path| {
        std::path::Path::new(path)
            .join(".git")
            .try_exists()
            .unwrap_or(true)
    });
    Some(Checkout {
        cwd: worktree.unwrap_or(&root).to_owned(),
        root,
    })
}

pub struct Lookup<'a> {
    pub linked: &'a HashSet<String>,
    /// The branches this sweep may look up; every one when there is no limit.
    pub due: Option<&'a HashSet<String>>,
    pub merge: Option<&'a Merge>,
    /// The thread would settle by age unless an open pull request keeps it.
    pub is_deferred: bool,
}

/// What a thread's pull request says: `Err` when nothing can be decided by it now, `Ok(None)` for
/// a branch without one. `would_settle` spares the host reads that could change nothing.
pub async fn find(
    state: &SharedState,
    thread: &Value,
    lookup: Lookup<'_>,
    would_settle: impl Fn(&Value) -> bool,
) -> Result<Option<Value>, ()> {
    let settings = crate::forge::settings(state);
    let id = str_field(thread, "id").unwrap_or_default();
    let is_closed = with_held(|held| held.shell_closed.remove(id));
    let place = checkout(state, thread).await;
    let branch = str_field(thread, "branch");
    if let Some(reference) = reference_of(thread) {
        if thread["linkedPullRequest"].is_null()
            && lookup.linked.contains(&key_of_reference(reference))
        {
            return Err(());
        }
        let found = match lookup.merge.filter(|merge| merge.is_of(reference)) {
            Some(merge) => json!({
                "state": "merged",
                "closedAt": null,
                "mergedAt": merge.merged_at,
            }),
            None => read_reference(state, reference, is_closed).await?,
        };
        let (Some(branch), Some(place)) = (branch, &place) else {
            return Ok(Some(found));
        };
        if found["state"] == "open" {
            return Ok(Some(found));
        }
        if !would_settle(&found) {
            return Err(());
        }
        // A reused branch can have a new one, which this thread then waits for.
        let current = branch_pull_request(&settings, &place.cwd, branch, true).await;
        if let Some(current) = current.map_err(drop)?
            && current["state"] == "open"
        {
            let identity = crate::forge::identity::resolve_fresh(&place.root).await;
            if matches_project(&current, Some(identity.as_ref().ok_or(())?)) {
                return Ok(Some(current));
            }
        }
        return Ok(Some(found));
    }
    let Some(branch) = branch else {
        return Ok(None);
    };
    let place = place.ok_or(())?;
    let key = branch_key(thread);
    if !is_closed && !lookup.is_deferred && lookup.due.is_some_and(|due| !due.contains(&key)) {
        return Err(());
    }
    let look = |refresh| branch_pull_request(&settings, &place.cwd, branch, refresh);
    let found = look(is_closed).await.map_err(drop)?;
    with_held(|held| {
        let rechecks = held.rechecks.get_or_insert_default();
        rechecks.record(&key, now_ms(), found.is_some());
    });
    let Some(found) = found else {
        return Ok(None);
    };
    let owned = |found: &Value| is_owned(found, lookup.linked);
    if is_closed || found["state"] == "open" {
        return if owned(&found) {
            Err(())
        } else {
            Ok(Some(found))
        };
    }
    if !lookup.is_deferred && (owned(&found) || !would_settle(&found)) {
        return Err(());
    }
    match look(true).await.map_err(drop)? {
        Some(fresh) if owned(&fresh) => Err(()),
        fresh => Ok(fresh),
    }
}

async fn read_reference(
    state: &SharedState,
    reference: &Value,
    is_closed: bool,
) -> Result<Value, ()> {
    let text = |key: &str| str_field(reference, key).unwrap_or_default().to_owned();
    let number = reference["number"].as_u64().unwrap_or_default();
    let read = Ref {
        project_id: text("projectId"),
        host: None,
        repository: text("repository"),
        number,
        expected_account_id: None,
    };
    let key = format!(
        "{}\0{}\0{number}",
        read.project_id,
        read.repository.to_lowercase()
    );
    let now = now_ms();
    let is_quiet = with_held(|held| {
        if is_closed {
            held.quiet.remove(&key);
        }
        held.quiet
            .retain(|_, read_at| now - *read_at < QUIET_READ_MS);
        held.quiet.contains_key(&key)
    });
    if is_quiet {
        return Ok(json!({"state": "open", "closedAt": null, "mergedAt": null}));
    }
    let options = SummaryOptions {
        recover_transient_failure: false,
        bypass_cache: is_closed,
        ..SummaryOptions::default()
    };
    let summary = summary_with(state, &read, options).await.map_err(drop)?;
    let updated = summary["updatedAt"].as_str().and_then(parse_iso);
    if summary["state"] == "open" && updated.is_some_and(|at| now - at >= QUIET_AFTER_MS) {
        with_held(|held| {
            let is_paused = held
                .quiet_paused_at
                .is_some_and(|at| now - at < QUIET_READ_MS);
            if !is_paused {
                held.quiet.insert(key, now);
            }
        });
    }
    Ok(json!({
        "state": summary["state"],
        "closedAt": summary["closedAt"],
        "mergedAt": summary["mergedAt"],
    }))
}
