//! Which cleanup rules a project has, and what a thread's state says about its worktree.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use crate::orchestration::settlement::QUEUED_TURN_START_GRACE_MS;
use crate::time::parse_iso;

pub const DAY_MS: i64 = 86_400_000;
/// `MAX_OVERDUE_ARM_MS` (`usageLimitRecovery.ts`).
const MAX_OVERDUE_ARM_MS: i64 = 24 * 60 * 60 * 1_000;

/// `WorktreeCleanupRules`.
#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    pub keep_when: KeepWhen,
    pub after_days: Option<i64>,
    pub settled_after_days: Option<i64>,
    pub on_merge: bool,
    pub on_delete: bool,
    pub unchanged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepWhen {
    AnyLocalFiles,
    UncommittedChanges,
    TrackedChanges,
}

fn read_rules(rules: &Value) -> Rules {
    let on = |key: &str| rules[key] == true;
    Rules {
        // An unknown value keeps the most.
        keep_when: match rules["worktreeKeepWhen"].as_str() {
            Some("tracked-changes") => KeepWhen::TrackedChanges,
            None | Some("uncommitted-changes") => KeepWhen::UncommittedChanges,
            Some(_) => KeepWhen::AnyLocalFiles,
        },
        after_days: rules["worktreeAfterDays"].as_i64(),
        settled_after_days: rules["worktreeSettledAfterDays"].as_i64(),
        on_merge: on("worktreeOnMerge"),
        on_delete: on("worktreeOnDelete"),
        unchanged: on("worktreeUnchanged"),
    }
}

impl Rules {
    /// `resolveWorktreeCleanup`: a project's own policy, else the environment's.
    pub fn resolve(settings: &Map<String, Value>, project_id: Option<&str>) -> Rules {
        let environment = read_rules(settings.get("storageCleanup").unwrap_or(&Value::Null));
        let policy = project_id
            .and_then(|id| {
                settings
                    .get("projectSettingsOverrides")?
                    .get(id)?
                    .get("worktreeCleanup")
            })
            .or_else(|| settings.get("worktreeCleanup"))
            .unwrap_or(&Value::Null);
        match policy["mode"].as_str() {
            Some("custom") => read_rules(&policy["rules"]),
            Some("off") => Rules {
                after_days: None,
                settled_after_days: None,
                on_merge: false,
                on_delete: false,
                unchanged: false,
                ..environment
            },
            _ => environment,
        }
    }

    pub fn enabled(&self) -> bool {
        self.after_days.is_some()
            || self.settled_after_days.is_some()
            || self.on_merge
            || self.on_delete
            || self.unchanged
    }
}

/// `anyWorktreePolicy`.
pub fn any_policy(settings: &Map<String, Value>, predicate: impl Fn(&Rules) -> bool) -> bool {
    predicate(&Rules::resolve(settings, None))
        || settings
            .get("projectSettingsOverrides")
            .and_then(Value::as_object)
            .is_some_and(|overrides| {
                overrides
                    .keys()
                    .any(|id| predicate(&Rules::resolve(settings, Some(id))))
            })
}

/// The parts of the settings a change of which starts a sweep.
pub fn cleanup_settings(settings: &Map<String, Value>) -> Value {
    let get = |key: &str| settings.get(key).cloned().unwrap_or(Value::Null);
    let projects: Map<String, Value> = settings
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(id, entry)| Some((id.clone(), entry.get("worktreeCleanup")?.clone())))
        .collect();
    serde_json::json!([get("storageCleanup"), get("worktreeCleanup"), projects])
}

/// The settings that decide whether a run is held for its usage limit reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub auto_resume: bool,
    pub snooze: bool,
}

impl Limits {
    pub fn read(settings: &Map<String, Value>) -> Limits {
        let on = |key: &str| settings.get(key) == Some(&Value::Bool(true));
        Limits {
            auto_resume: on("autoResumeLimitedThreads"),
            snooze: on("snoozeLimitedThreads"),
        }
    }
}

pub fn ms(thread: &Value, key: &str) -> Option<i64> {
    thread[key].as_str().and_then(parse_iso)
}

pub fn id(thread: &Value) -> &str {
    thread["id"].as_str().unwrap_or_default()
}

fn parent_id(thread: &Value) -> Option<&str> {
    thread["lineage"]["parentThreadId"].as_str()
}

pub fn is_subagent(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent"
}

pub fn parent<'a>(thread: &Value, by_id: &HashMap<&str, &'a Value>) -> Option<&'a Value> {
    by_id.get(parent_id(thread)?).copied()
}

/// `threadHasQueuedTurnStart` for a shell.
fn has_queued_turn_start(thread: &Value, now: i64) -> bool {
    let Some(message_at) = ms(thread, "latestUserMessageAt") else {
        return false;
    };
    if thread["status"] == "failed" || (now - message_at).abs() > QUEUED_TURN_START_GRACE_MS {
        return false;
    }
    thread["latestRunId"].is_null()
        || [
            "latestRunRequestedAt",
            "latestRunStartedAt",
            "latestRunCompletedAt",
        ]
        .iter()
        .all(|key| ms(thread, key).is_none_or(|at| at < message_at))
}

/// `heldForLimitRecovery`: a run held for its usage limit reset has its work still ahead of it,
/// and a fresh worktree would otherwise look unchanged and be removed before it runs.
fn held_for_limit_recovery(thread: &Value, now: i64, limits: Limits) -> bool {
    let Some(reset_at) = thread["usageLimitResetAt"]
        .as_str()
        .filter(|at| !at.is_empty())
    else {
        return false;
    };
    if thread["status"] != "failed"
        || thread["lastErrorClass"] != "usage_limit"
        || !thread["archivedAt"].is_null()
        || thread["settledOverride"] == "settled"
    {
        return false;
    }
    let reset = parse_iso(reset_at);
    let recovery = &thread["limitRecovery"];
    if recovery.is_object()
        && recovery["runId"] == thread["latestRunId"]
        && recovery["resetAt"] == reset_at
    {
        // An auto-resume holds until its continuation replaces the failed run.
        return recovery["autoResume"] == true
            || (recovery["snooze"] == true && reset.is_some_and(|at| at > now));
    }
    // The recovery worker arms this failure on a later tick; hold it until then. Like the worker,
    // skip a reset that had already passed when the run ended or that is too overdue to arm.
    let ended = ms(thread, "latestRunCompletedAt")
        .or_else(|| ms(thread, "updatedAt"))
        .unwrap_or(i64::MIN);
    let Some(reset) = reset.filter(|at| *at > ended && now - at <= MAX_OVERDUE_ARM_MS) else {
        return false;
    };
    limits.auto_resume || (limits.snooze && reset > now)
}

/// `threadIdle`.
pub fn is_idle(thread: &Value, now: i64, limits: Limits) -> bool {
    thread["activeRunId"].is_null()
        && matches!(
            thread["status"].as_str(),
            Some("idle" | "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back")
        )
        && thread["pendingBackgroundTasks"]
            .as_array()
            .is_none_or(Vec::is_empty)
        && thread["pendingRuntimeRequest"].is_null()
        && !has_queued_turn_start(thread, now)
        && !held_for_limit_recovery(thread, now, limits)
}

/// `storageCleanupThreadIdle`.
pub fn is_worktree_idle(thread: &Value, now: i64, limits: Limits) -> bool {
    !thread["worktreePath"].is_null() && is_idle(thread, now, limits)
}

/// `storageCleanupActivityAt`: PR metadata refreshes must not reset the inactivity clock.
pub fn activity_at(thread: &Value) -> i64 {
    [
        "createdAt",
        "latestUserMessageAt",
        "latestRunRequestedAt",
        "latestRunStartedAt",
        "latestRunCompletedAt",
    ]
    .iter()
    .filter_map(|key| ms(thread, key))
    .max()
    .unwrap_or(i64::MAX)
}

/// `worktreeOwner`: only a complete subagent or side chat chain within this worktree shares
/// ownership.
pub fn owner<'a>(threads: &[&'a Value]) -> Option<&'a Value> {
    if let [only] = threads {
        return Some(only);
    }
    let by_id: HashMap<&str, &'a Value> = threads.iter().map(|t| (id(t), *t)).collect();
    let mut tops = threads.iter().filter(|t| parent(t, &by_id).is_none());
    let owner = *tops.next()?;
    if tops.next().is_some() {
        return None;
    }
    for thread in threads {
        let mut current = *thread;
        let mut seen = HashSet::new();
        while id(current) != id(owner) {
            let shares = is_subagent(current) || current["lineage"]["sideChat"] == true;
            if !shares
                || current["lineage"]["rootThreadId"] != owner["lineage"]["rootThreadId"]
                || !seen.insert(id(current))
            {
                return None;
            }
            current = parent(current, &by_id)?;
        }
    }
    Some(owner)
}

/// `worktreeSettlementChain`: the thread, and the idle parents up to the one that is settled;
/// empty when none is.
pub fn settlement_chain<'a>(
    thread: &'a Value,
    by_id: &HashMap<&str, &'a Value>,
    now: i64,
    limits: Limits,
) -> Vec<&'a Value> {
    let mut chain = vec![thread];
    let mut current = thread;
    while current["settledAt"].is_null() {
        if !is_subagent(current)
            || current["settledOverride"] == "active"
            || !current["pinnedAt"].is_null()
        {
            return Vec::new();
        }
        let next = parent(current, by_id).filter(|next| {
            !chain.iter().any(|member| id(member) == id(next))
                && next["projectId"] == thread["projectId"]
                && next["lineage"]["rootThreadId"] == thread["lineage"]["rootThreadId"]
                && is_idle(next, now, limits)
        });
        let Some(next) = next else {
            return Vec::new();
        };
        chain.push(next);
        current = next;
    }
    chain
}

/// What the merge rule knows about a worktree.
pub struct Head<'a> {
    pub branch: &'a str,
    pub default_branch: &'a str,
    pub sha: &'a str,
    pub integrated: bool,
    /// T3 checked this pull request out onto the branch, under a fork-safe name.
    pub checked_out: bool,
}

/// `storageCleanupPullRequestMerged`: squash and rebase merges require the merged PR to name this
/// exact head commit.
pub fn pull_request_merged(pull_request: Option<&Value>, head: &Head<'_>) -> bool {
    pull_request.is_some_and(|pr| {
        pr["state"] == "merged"
            && (head.integrated
                || ((pr["headRef"] == head.branch || head.checked_out)
                    && pr["baseRef"] == head.default_branch
                    && pr["headSha"] == head.sha))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: &str = "2026-05-02T00:00:00.000Z";

    fn failed_on_limit(reset: &str, recovery: Value) -> Value {
        json!({
            "id": "t", "status": "failed", "lastErrorClass": "usage_limit", "latestRunId": "r",
            "usageLimitResetAt": reset, "limitRecovery": recovery, "worktreePath": "/w",
            "latestRunCompletedAt": "2026-05-01T12:00:00.000Z",
        })
    }

    #[test]
    fn a_run_waiting_for_its_limit_reset_keeps_its_worktree() {
        let now = parse_iso(NOW).unwrap();
        let off = Limits {
            auto_resume: false,
            snooze: false,
        };
        let resume = Limits {
            auto_resume: true,
            ..off
        };
        let snooze = Limits {
            snooze: true,
            ..off
        };
        let ahead = "2026-05-02T01:00:00.000Z";
        let passed = "2026-05-01T23:00:00.000Z";
        let armed = |reset: &str, auto: bool, snooze: bool| json!({"runId": "r", "resetAt": reset, "autoResume": auto, "snooze": snooze});
        for (thread, limits, idle) in [
            (failed_on_limit(ahead, Value::Null), off, true),
            (failed_on_limit(ahead, Value::Null), resume, false),
            (failed_on_limit(ahead, Value::Null), snooze, false),
            (failed_on_limit(passed, Value::Null), resume, false),
            (failed_on_limit(passed, Value::Null), snooze, true),
            // The reset had passed when the run ended, so nothing will resume it.
            (
                failed_on_limit("2026-05-01T11:00:00.000Z", Value::Null),
                resume,
                true,
            ),
            (
                failed_on_limit(passed, armed(passed, true, false)),
                off,
                false,
            ),
            (
                failed_on_limit(passed, armed(passed, false, true)),
                off,
                true,
            ),
            (
                failed_on_limit(ahead, armed(ahead, false, true)),
                off,
                false,
            ),
            // Armed for an older reset: the settings decide again.
            (
                failed_on_limit(ahead, armed(passed, true, false)),
                off,
                true,
            ),
        ] {
            assert_eq!(is_worktree_idle(&thread, now, limits), idle, "{thread}");
        }
    }

    #[test]
    fn only_a_whole_subagent_chain_shares_a_worktree() {
        let thread = |id: &str, parent: Option<&str>, kind: &str, root: &str| json!({"id": id, "lineage": {"parentThreadId": parent, "relationshipToParent": kind, "rootThreadId": root}});
        let top = thread("a", None, "root", "a");
        let child = thread("b", Some("a"), "subagent", "a");
        let grandchild = thread("c", Some("b"), "subagent", "a");
        let fork = thread("d", Some("a"), "fork", "a");
        assert_eq!(owner(&[&grandchild, &top, &child]), Some(&top));
        assert_eq!(owner(&[&grandchild, &top]), None);
        assert_eq!(owner(&[&top, &fork]), None);
        let looped = [
            thread("x", Some("y"), "subagent", "x"),
            thread("y", Some("x"), "subagent", "x"),
        ];
        assert_eq!(owner(&[&top, &looped[0], &looped[1]]), None);
    }
}
