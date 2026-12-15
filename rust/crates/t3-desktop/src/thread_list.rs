//! The sidebar's sections (`client-runtime/state/threadList.ts` `partitionThreadList`): pinned,
//! active (by return time), Working, Snoozed (by wake) and Settled. Shared by the sidebar, the
//! settle navigation and the palette.

use serde_json::Value;
use t3_client::store::ShellState;
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};

use crate::snooze;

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

fn field<'a>(thread: &'a ThreadShell, name: &str) -> &'a str {
    thread
        .extra
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// When a thread last came back to the user (`threadInbox.ts` `inboxThreadSortKey`).
fn returned_at(thread: &ThreadShell) -> String {
    [
        thread.created_at.as_str(),
        field(thread, "unsettledAt"),
        field(thread, "latestRunRequestedAt"),
        field(thread, "latestRunCompletedAt"),
    ]
    .into_iter()
    .max()
    .unwrap_or_default()
    .to_owned()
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

impl Shelves {
    pub fn of(shell: &ShellState, query: &str, now_ms: i64) -> Self {
        let mut visible: Vec<&ThreadShell> = shell
            .threads
            .values()
            .filter(|thread| {
                thread.is_listed() && thread.archived_at.is_none() && thread.deleted_at.is_none()
            })
            .filter(|thread| query.is_empty() || thread.title.to_lowercase().contains(query))
            .collect();
        visible.sort_by_cached_key(|thread| std::cmp::Reverse(returned_at(thread)));
        let mut shelves = Self::default();
        let mut pinned = Vec::new();
        let mut snoozed = Vec::new();
        for thread in visible {
            if snooze::effective(thread, now_ms) {
                let wake = snooze::snoozed_until(thread)
                    .and_then(crate::time::parse_iso_ms)
                    .unwrap_or(i64::MAX);
                shelves.next_wake_ms = Some(shelves.next_wake_ms.map_or(wake, |w| w.min(wake)));
                snoozed.push((wake, thread.id.clone()));
            } else if is_settled(thread) {
                shelves.settled.push(thread.id.clone());
            } else if is_pinned(thread) {
                let key = thread
                    .extra
                    .get("pinOrderKey")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                pinned.push((key, thread.id.clone()));
            } else if is_working(thread) {
                shelves.working.push(thread.id.clone());
            } else {
                shelves.active.push(thread.id.clone());
            }
        }
        pinned.sort_by(|a, b| a.0.cmp(&b.0));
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
        shelves.pinned = pinned.into_iter().map(|(_, id)| id).collect();
        snoozed.sort_by_key(|(wake, _)| *wake);
        shelves.snoozed = snoozed.into_iter().map(|(_, id)| id).collect();
        shelves
    }

    /// Where to go after `id` leaves the list (`planForwardNavigation`): the row below it among
    /// pinned and active threads, else the row above, else nothing.
    pub fn neighbour(&self, id: &ThreadId) -> Option<ThreadId> {
        let rows: Vec<&ThreadId> = self.pinned.iter().chain(&self.active).collect();
        let at = rows.iter().position(|row| *row == id)?;
        rows.get(at + 1)
            .or_else(|| at.checked_sub(1).and_then(|before| rows.get(before)))
            .map(|row| (*row).clone())
    }
}
