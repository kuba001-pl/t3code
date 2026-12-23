//! The sidebar's sections (`client-runtime/state/threadList.ts` `partitionThreadList`): pinned,
//! active (by return time or place), Working, Snoozed (by wake) and Settled. Shared by the sidebar, the
//! settle navigation and the palette.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use t3_client::store::ShellState;
use t3_client::t3_protocol::common::{ProjectId, ThreadId};
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};

use crate::{snooze, thread_order};

/// Thread ids per section, in list order.
#[derive(Default)]
pub struct Shelves {
    pub pinned: Vec<ThreadId>,
    pub active: Vec<ThreadId>,
    pub working: Vec<ThreadId>,
    pub snoozed: Vec<ThreadId>,
    pub settled: Vec<ThreadId>,
    /// The soonest snooze wake, when the list has to change on its own.
    pub next_wake_ms: Option<i64>,
}

pub fn field<'a>(thread: &'a ThreadShell, name: &str) -> &'a str {
    thread
        .extra
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// When the user last wrote in a thread (`sortWorkingThreadsBySend`).
fn last_send(thread: &ThreadShell) -> &str {
    let sent = match thread.extra.contains_key("latestUserAuthoredMessageAt") {
        true => field(thread, "latestUserAuthoredMessageAt"),
        false => field(thread, "latestRunRequestedAt"),
    };
    sent.max(&thread.created_at)
}

pub fn is_settled(thread: &ThreadShell) -> bool {
    thread.settled_override.as_deref() == Some("settled")
}

pub fn is_pinned(thread: &ThreadShell) -> bool {
    thread
        .extra
        .get("pinnedAt")
        .is_some_and(|value| !value.is_null())
}

/// A thread's group (`ThreadGroup`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
}

impl Group {
    pub fn new(name: String) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name,
        }
    }

    pub fn wire(&self) -> Value {
        json!({"id": self.id, "name": self.name})
    }
}

pub fn group(thread: &ThreadShell) -> Option<Group> {
    let group = thread.extra.get("group")?;
    Some(Group {
        id: group["id"].as_str()?.to_owned(),
        name: group["name"].as_str()?.to_owned(),
    })
}

pub fn group_id(thread: &ThreadShell) -> Option<&str> {
    thread.extra.get("group")?["id"].as_str()
}

/// The groups the list shows, once each, by name.
pub fn groups(shell: &ShellState) -> Vec<Group> {
    let mut seen = HashSet::new();
    let mut threads = listed(shell);
    threads.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let mut groups: Vec<Group> = threads
        .into_iter()
        .filter_map(group)
        .filter(|group| seen.insert(group.id.clone()))
        .collect();
    groups.sort_by_key(|group| group.name.to_lowercase());
    groups
}

/// The stored keys a drop reads: every thread's place in Pinned and in Active, where a thread
/// without one sorts by its return.
pub fn drop_keys(
    shell: &ShellState,
    active: &[ThreadId],
    grouped: bool,
) -> (thread_order::Keys, thread_order::Keys) {
    let mut visible = listed(shell);
    visible.sort_by_key(|thread| std::cmp::Reverse(last_send(thread)));
    let rows: Vec<_> = active
        .iter()
        .filter_map(|id| shell.threads.get(id))
        .collect();
    let stored = |thread: &&ThreadShell| {
        let key = field(thread, "activeOrderKey");
        let key = (!key.is_empty()).then(|| key.to_owned());
        (thread.id.clone(), key)
    };
    let mut keys: thread_order::Keys = visible.iter().map(stored).collect();
    let sorted = thread_order::active_keys(&rows, &visible, grouped);
    keys.extend(sorted.into_iter().map(|(id, key)| (id, Some(key))));
    (thread_order::pinned_keys(visible.into_iter()), keys)
}

/// In the list at all: not a subagent, side chat or workflow step, a
/// task shown under its parent, archived or deleted.
fn visible(shell: &ShellState, thread: &ThreadShell) -> bool {
    shell.family.is_listed(thread) && thread.archived_at.is_none() && thread.deleted_at.is_none()
}

/// `filterVisibleThreadListThreads`: a thread that moved to another machine is left out only while
/// the list has the one it continues as.
fn listed(shell: &ShellState) -> Vec<&ThreadShell> {
    let continues_here = |thread: &ThreadShell| {
        let Some(handoff) = thread.extra.get("handoff") else {
            return false;
        };
        handoff["state"] == "departed"
            && handoff["threadId"]
                .as_str()
                .and_then(|id| shell.threads.get(id))
                .is_some_and(|there| there.id != thread.id && visible(shell, there))
    };
    let threads = shell
        .threads
        .values()
        .filter(|thread| visible(shell, thread));
    threads.filter(|thread| !continues_here(thread)).collect()
}

/// `adjacentGroupMembers`: a group's threads list together at its first member's place, or with
/// `first` before every ungrouped thread.
fn gather(ids: &mut Vec<ThreadId>, shell: &ShellState, first: bool) {
    let group_of = |id: &ThreadId| shell.threads.get(id).and_then(group_id);
    let mut blocks: Vec<Vec<ThreadId>> = Vec::new();
    let mut at: HashMap<&str, usize> = HashMap::new();
    for id in ids.iter() {
        match group_of(id) {
            Some(group) => {
                let index = *at.entry(group).or_insert_with(|| {
                    blocks.push(Vec::new());
                    blocks.len() - 1
                });
                blocks[index].push(id.clone());
            }
            None => blocks.push(vec![id.clone()]),
        }
    }
    if at.is_empty() {
        return;
    }
    if first {
        blocks.sort_by_key(|block| group_of(&block[0]).is_none());
    }
    *ids = blocks.into_iter().flatten().collect();
}

fn is_working(thread: &ThreadShell) -> bool {
    thread.pending_runtime_request.is_none()
        && matches!(
            thread.status,
            ThreadStatus::Preparing
                | ThreadStatus::Queued
                | ThreadStatus::Starting
                | ThreadStatus::Running
                | ThreadStatus::Waiting
        )
}

/// What the settings and the project filter make of the list.
#[derive(Clone, Default, PartialEq)]
pub struct Arrangement {
    /// The server's Thread groups setting.
    pub grouped: bool,
    pub working_shelf: bool,
    /// Active threads go by the user's latest message instead of their places.
    pub folders: bool,
    /// The projects the list is narrowed to.
    pub projects: Option<HashSet<ProjectId>>,
}

impl Arrangement {
    pub fn current(session: &crate::session::Session, cx: &gpui_kit::App) -> Self {
        Self {
            grouped: session.lists_groups(),
            working_shelf: crate::prefs::working_shelf(),
            folders: crate::prefs::folders(),
            projects: crate::sidebar::scoped_projects(session, cx),
        }
    }
}

impl Shelves {
    pub fn of(shell: &ShellState, now_ms: i64, arrangement: &Arrangement) -> Self {
        let &Arrangement {
            grouped,
            working_shelf,
            folders,
            ref projects,
        } = arrangement;
        let mut visible = listed(shell);
        if let Some(projects) = projects {
            visible.retain(|thread| projects.contains(&thread.project_id));
        }
        visible.sort_by_key(|thread| std::cmp::Reverse(last_send(thread)));
        let mut shelves = Self::default();
        let (mut pinned, mut active) = (Vec::new(), Vec::new());
        let mut snoozed = Vec::new();
        for thread in visible.iter().copied() {
            if snooze::effective(thread, now_ms) {
                let wake = snooze::snoozed_until(thread)
                    .and_then(crate::time::parse_iso_ms)
                    .unwrap_or(i64::MAX);
                shelves.next_wake_ms = Some(shelves.next_wake_ms.map_or(wake, |w| w.min(wake)));
                snoozed.push((wake, thread.id.clone()));
            } else if is_settled(thread) {
                shelves.settled.push(thread.id.clone());
            } else if is_pinned(thread) {
                pinned.push(thread);
            } else if working_shelf
                && is_working(thread)
                && !(grouped && group_id(thread).is_some())
            {
                shelves.working.push(thread.id.clone());
            } else {
                active.push(thread);
            }
        }
        if grouped {
            // `placePinnedGroups`: a pinned member keeps the whole group in Pinned.
            let groups: HashSet<&str> = pinned.iter().filter_map(|row| group_id(row)).collect();
            let (joining, stay): (Vec<_>, Vec<_>) = active
                .into_iter()
                .partition(|row| group_id(row).is_some_and(|group| groups.contains(group)));
            pinned.extend(joining);
            active = stay;
        }
        thread_order::sort_pinned(&mut pinned, grouped);
        if !folders {
            thread_order::sort_active(&mut active, &visible, grouped);
        }
        let ids = |rows: Vec<&ThreadShell>| rows.into_iter().map(|row| row.id.clone()).collect();
        shelves.pinned = ids(pinned);
        shelves.active = ids(active);
        // `sortSettledThreads`: the most recently settled first.
        shelves.settled.sort_by_cached_key(|id| {
            std::cmp::Reverse(
                shell
                    .threads
                    .get(id)
                    .and_then(|thread| thread.settled_at.clone())
                    .unwrap_or_default(),
            )
        });
        snoozed.sort_by_key(|(wake, _)| *wake);
        shelves.snoozed = snoozed.into_iter().map(|(_, id)| id).collect();
        if grouped {
            gather(&mut shelves.pinned, shell, false);
            gather(&mut shelves.active, shell, true);
            gather(&mut shelves.snoozed, shell, true);
            gather(&mut shelves.settled, shell, false);
        }
        shelves
    }

    /// Where to go after `leaving` (with the open `id` among them) leave the list
    /// (`planForwardNavigation`): the next row below among pinned and active threads, else the
    /// nearest above, else nothing. `hidden` rows are inside a collapsed group.
    pub fn neighbour(
        &self,
        id: &ThreadId,
        leaving: &[ThreadId],
        hidden: impl Fn(&ThreadId) -> bool,
    ) -> Option<ThreadId> {
        let rows: Vec<&ThreadId> = self.pinned.iter().chain(&self.active).collect();
        let at = rows.iter().position(|row| *row == id)?;
        let stays = |row: &&&ThreadId| !leaving.contains(row) && !hidden(row);
        rows[at + 1..]
            .iter()
            .find(stays)
            .or_else(|| rows[..at].iter().rev().find(stays))
            .map(|row| (*row).clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(threads: &[(&str, Option<&str>, bool)]) -> ShellState {
        let mut shell = ShellState::default();
        for (index, (id, group, pinned)) in threads.iter().enumerate() {
            let mut thread = json!({
                "createdBy": "user", "creationSource": "web", "id": id, "projectId": "p",
                "title": id, "providerInstanceId": "codex",
                "modelSelection": {"instanceId": "codex", "model": "m"},
                "runtimeMode": "full-access", "interactionMode": "default",
                "branch": null, "worktreePath": null,
                "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": id},
                "latestRunId": null, "activeRunId": null, "status": "idle",
                "pendingRuntimeRequest": null, "hasActionableProposedPlan": false,
                "itemCount": 0, "visibleItemCount": 0,
                "createdAt": format!("2026-01-01T00:00:{:02}.000Z", 59 - index),
                "updatedAt": "2026-01-01T00:00:00.000Z",
                "archivedAt": null, "settledOverride": null, "settledAt": null, "deletedAt": null,
            });
            if let Some(group) = group {
                thread["group"] = json!({"id": group, "name": group});
            }
            if *pinned {
                thread["pinnedAt"] = json!("2026-01-01T00:00:00.000Z");
                thread["pinOrderKey"] = json!("n");
            }
            shell
                .threads
                .insert((*id).into(), serde_json::from_value(thread).unwrap());
        }
        shell
    }

    #[test]
    fn groups_list_together_and_follow_a_pinned_member() {
        let shell = shell(&[
            ("a", None, false),
            ("b", Some("g"), false),
            ("c", Some("h"), false),
            ("d", Some("g"), false),
            ("e", Some("h"), true),
        ]);
        let arrangement = |grouped| Arrangement {
            grouped,
            working_shelf: true,
            ..Default::default()
        };
        let plain = Shelves::of(&shell, 0, &arrangement(false));
        assert_eq!(plain.active, ["a", "b", "c", "d"]);
        let grouped = Shelves::of(&shell, 0, &arrangement(true));
        assert_eq!(grouped.pinned, ["e", "c"]);
        assert_eq!(grouped.active, ["d", "b", "a"]);
        let leaving = ["b".to_owned(), "d".to_owned()];
        assert_eq!(
            grouped.neighbour(&leaving[0], &leaving, |_| false),
            Some("a".into())
        );
        assert_eq!(
            grouped.neighbour(&"a".into(), &["a".into()], |row| row == "d"),
            Some("b".into())
        );
    }
}
