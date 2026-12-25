//! What a thread is doing, as its row, its title and its notifications tell it
//! (`client-runtime/state/threadStatus.ts`, and `threadShell.ts` for what its children ask).

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use t3_protocol::common::{CreationSource, ThreadId};
use t3_protocol::shell::{ThreadShell, ThreadStatus};

/// The dot and label a thread row shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThreadIndicator {
    /// An approval is waiting on the user.
    Approval,
    /// A question is waiting on the user.
    Input,
    /// A guest's message is waiting to be sent or dismissed.
    Request,
    Preparing,
    Working,
    /// Work it left running, or another thread, holds it.
    Waiting,
    Failed,
    /// Stopped by the plan's usage limit.
    Limited,
    /// Finished since the user last opened it.
    Done,
    Idle,
}

impl ThreadIndicator {
    /// The user has to act.
    pub fn needs_attention(self) -> bool {
        matches!(
            self,
            Self::Approval | Self::Input | Self::Request | Self::Limited
        )
    }
}

/// What a thread's children ask of its user, weakest first. A question only the user can answer
/// is a question to every reader, but it does not wait for the thread's own agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ask {
    Input,
    UserOnlyInput,
    Approval,
}

/// What the rows say together that none says alone.
#[derive(Debug, Clone, Default)]
pub struct Family {
    asks: HashMap<ThreadId, Ask>,
    /// Threads with a task at work on another machine.
    remote_work: HashSet<ThreadId>,
    /// Tasks shown under the listed thread that delegated them.
    under_parent: HashSet<ThreadId>,
}

fn field<'a>(thread: &'a ThreadShell, name: &str) -> Option<&'a str> {
    thread.extra.get(name).and_then(Value::as_str)
}

fn flag(value: &Value, name: &str) -> bool {
    value.get(name).and_then(Value::as_bool) == Some(true)
}

pub fn background_tasks(thread: &ThreadShell) -> impl Iterator<Item = &Value> {
    let tasks = thread.extra.get("pendingBackgroundTasks");
    tasks.and_then(Value::as_array).into_iter().flatten()
}

/// `backgroundWorkHoldsCompletion`.
fn work_holds(thread: &ThreadShell) -> bool {
    background_tasks(thread).any(|task| {
        flag(task, "awaited")
            || matches!(task["kind"].as_str(), Some("subagent" | "background_task"))
    })
}

/// `backgroundWorkNeedsUserAction`: a sign-in link and the like.
fn waits_on_user(thread: &ThreadShell) -> bool {
    background_tasks(thread).any(|task| flag(task, "needsUserAction"))
}

/// `monitorHoldsWakeCompletion`.
fn monitor_holds(thread: &ThreadShell) -> bool {
    thread.extra.get("latestRunBackgroundWake") == Some(&Value::Bool(true))
        && background_tasks(thread).any(|task| {
            let id = task["taskId"].as_str().unwrap_or_default();
            task["kind"] == "monitor" && !id.starts_with("pull-request-watch:")
        })
}

/// The status of the thread's runtime (`shellRuntime`); `None` before its first run.
fn runtime(thread: &ThreadShell) -> Option<&str> {
    if work_holds(thread) && thread.status != ThreadStatus::Failed {
        return Some("idle");
    }
    let activity = thread.activity_run_status.as_ref();
    let activity = activity.and_then(Option::as_deref);
    if thread.latest_run_id.is_none() && activity.is_none() {
        return None;
    }
    activity.or(Some(match thread.status {
        ThreadStatus::Idle => "idle",
        ThreadStatus::Preparing => "preparing",
        ThreadStatus::Queued => "queued",
        ThreadStatus::Starting => "starting",
        ThreadStatus::Running => "running",
        ThreadStatus::Waiting => "waiting",
        ThreadStatus::Failed => "failed",
        _ => "ended",
    }))
}

/// The run that stands for a thread whose row says it is idle has completed.
fn completed(thread: &ThreadShell) -> bool {
    thread.latest_run_id.is_some()
        && matches!(thread.status, ThreadStatus::Completed | ThreadStatus::Idle)
}

/// Whether a guest's message waits for the owner (`pendingGuestMessageCount`).
pub fn guest_waiting(thread: &ThreadShell) -> bool {
    let count = thread.extra.get("pendingGuestMessageCount");
    count.and_then(Value::as_u64).is_some_and(|count| count > 0)
}

/// `hasUnseenCompletion`: the latest run ended (not interrupted or cancelled) after the user last
/// opened the thread. A thread never opened has nothing to compare against: not unread.
pub fn unseen_completion(thread: &ThreadShell) -> bool {
    if thread.latest_run_id.is_none()
        || matches!(
            thread.status,
            ThreadStatus::Interrupted | ThreadStatus::Cancelled
        )
    {
        return false;
    }
    match (
        field(thread, "latestRunCompletedAt"),
        field(thread, "lastVisitedAt"),
    ) {
        (Some(completed), Some(visited)) => completed > visited,
        _ => false,
    }
}

/// `hasUnseenRunFailure`.
fn unseen_failure(thread: &ThreadShell) -> bool {
    let at = [
        "latestRunCompletedAt",
        "latestRunStartedAt",
        "latestRunRequestedAt",
    ];
    let failed = at.into_iter().find_map(|name| field(thread, name));
    match (failed, field(thread, "lastVisitedAt")) {
        (Some(failed), Some(visited)) => failed > visited,
        _ => true,
    }
}

/// A run is at work in it now (`isChildRunLive`).
fn live(thread: &ThreadShell) -> bool {
    match &thread.activity_run_status {
        Some(status) => status.is_some(),
        None => matches!(
            thread.status,
            ThreadStatus::Preparing
                | ThreadStatus::Starting
                | ThreadStatus::Running
                | ThreadStatus::Waiting
        ),
    }
}

fn request(thread: &ThreadShell) -> Option<Ask> {
    let request = thread.pending_runtime_request.as_ref()?;
    match request.kind.as_str() {
        "auth_refresh" => None,
        "user_input" if request.extra.get("userOnly") == Some(&Value::Bool(true)) => {
            Some(Ask::UserOnlyInput)
        }
        "user_input" => Some(Ask::Input),
        _ => Some(Ask::Approval),
    }
}

fn subagent(thread: &ThreadShell) -> bool {
    thread.lineage.relationship_to_parent.as_deref() == Some("subagent")
}

/// Where the thread was delegated from: the environment and the thread.
fn delegated_from(thread: &ThreadShell) -> Option<&str> {
    thread.extra.get("delegatedFrom")?["threadId"].as_str()
}

/// What the thread asks of the one that started it.
fn asks_parent(thread: &ThreadShell) -> Option<Ask> {
    let own = if thread.is_side_chat() {
        request(thread)
    } else if subagent(thread) || delegated_from(thread).is_some() {
        // Subagents of the provider's own ask on their parent.
        if subagent(thread) && thread.creation_source == CreationSource::Provider {
            return None;
        }
        request(thread).filter(|_| live(thread))
    } else {
        return None;
    };
    match own {
        Some(Ask::Approval) => own,
        _ if waits_on_user(thread) => Some(Ask::UserOnlyInput),
        own => own,
    }
}

/// The server is about to wake the idle parent for its child's question (`wakeIsPending`).
fn wake_is_pending(parent: &ThreadShell, asked: &str) -> bool {
    let since = |name: &str| field(parent, name).is_some_and(|at| at >= asked);
    let stopped = matches!(
        parent.status,
        ThreadStatus::Interrupted | ThreadStatus::Cancelled
    );
    parent.status == ThreadStatus::Queued
        || !(since("latestRunRequestedAt") || stopped && since("latestRunCompletedAt"))
}

impl Family {
    pub(crate) fn of(threads: &HashMap<ThreadId, ThreadShell>) -> Self {
        let mut family = Self::default();
        for child in threads.values() {
            let from = delegated_from(child).and_then(|id| threads.get(id));
            let from = from.filter(|parent| parent.id != child.id);
            if let Some(parent) = from {
                if parent.archived_at.is_none() {
                    family.under_parent.insert(child.id.clone());
                }
                let working = matches!(
                    runtime(child),
                    Some("preparing" | "queued" | "starting" | "running" | "waiting")
                );
                if parent.server != child.server
                    && child.archived_at.is_none()
                    && working
                    && child.extra.get("blockedOnThreadWait") != Some(&Value::Bool(true))
                {
                    family.remote_work.insert(parent.id.clone());
                }
            }
            if let Some(ask) = asks_parent(child) {
                family.flag(threads, child, ask);
            }
        }
        family
    }

    /// Marks the threads above this one, up its chain of subagents and side chats.
    fn flag(&mut self, threads: &HashMap<ThreadId, ThreadShell>, asking: &ThreadShell, ask: Ask) {
        let parent_of = |child: &ThreadShell| {
            let parent = if subagent(child) || child.is_side_chat() {
                child.lineage.parent_thread_id.as_deref()
            } else {
                delegated_from(child)
            };
            parent.and_then(|id| threads.get(id))
        };
        let asked = asking.pending_runtime_request.as_ref();
        let asked = asked.map(|request| request.created_at.as_str());
        let mut seen = HashSet::from([asking.id.as_str()]);
        let mut child = asking;
        while let Some(parent) = parent_of(child) {
            if !seen.insert(parent.id.as_str()) {
                return;
            }
            if ask == Ask::Input && !child.is_side_chat() {
                // A live coordinator can answer its child; an idle one needs the user.
                let waking = child.id == asking.id
                    && asked.is_some_and(|asked| wake_is_pending(parent, asked));
                if live(parent) || waking {
                    return;
                }
            }
            let held = self.asks.entry(parent.id.clone()).or_insert(ask);
            *held = ask.max(*held);
            child = parent;
        }
    }

    /// `isShownUnderParent`.
    pub fn is_listed(&self, thread: &ThreadShell) -> bool {
        thread.is_listed() && !self.under_parent.contains(&thread.id)
    }

    /// `resolveThreadListStatus`: what the thread is doing, whether or not the user saw it.
    pub fn status(&self, thread: &ThreadShell) -> ThreadIndicator {
        let own = request(thread);
        let asks = self.asks.get(&thread.id).copied();
        if own == Some(Ask::Approval) || asks == Some(Ask::Approval) {
            return ThreadIndicator::Approval;
        }
        if own.is_some() || asks.is_some() || waits_on_user(thread) {
            return ThreadIndicator::Input;
        }
        if guest_waiting(thread) {
            return ThreadIndicator::Request;
        }
        self.work(thread)
    }

    /// The same without anyone asking anything.
    pub fn work(&self, thread: &ThreadShell) -> ThreadIndicator {
        match runtime(thread) {
            Some("running") if thread.extra.get("blockedOnThreadWait") == Some(&true.into()) => {
                ThreadIndicator::Waiting
            }
            Some("preparing") => ThreadIndicator::Preparing,
            Some("queued" | "starting" | "running" | "waiting") => ThreadIndicator::Working,
            Some("idle") => ThreadIndicator::Waiting,
            Some("failed") if field(thread, "lastErrorClass") == Some("usage_limit") => {
                ThreadIndicator::Limited
            }
            Some("failed") => ThreadIndicator::Failed,
            _ if self.remote_work.contains(&thread.id) => ThreadIndicator::Working,
            _ => ThreadIndicator::Idle,
        }
    }

    /// `resolveThreadListRowStatus`, and Done for what finished unseen.
    pub fn indicator(&self, thread: &ThreadShell) -> ThreadIndicator {
        let settled = |thread| {
            if unseen_completion(thread) {
                ThreadIndicator::Done
            } else {
                ThreadIndicator::Idle
            }
        };
        match self.status(thread) {
            ThreadIndicator::Failed
                if thread.status == ThreadStatus::Failed && !unseen_failure(thread) =>
            {
                ThreadIndicator::Idle
            }
            ThreadIndicator::Idle => settled(thread),
            status => status,
        }
    }

    /// What the thread's notifications go by.
    pub fn moment(&self, thread: &ThreadShell) -> Moment {
        let mut status = self.status(thread);
        if status == ThreadIndicator::Idle && thread.status == ThreadStatus::Failed {
            status = ThreadIndicator::Failed;
        }
        let own = request(thread);
        // A child's request is known by its kind alone.
        let from_child = match status {
            ThreadIndicator::Approval => own != Some(Ask::Approval),
            ThreadIndicator::Input => {
                !matches!(own, Some(Ask::Input | Ask::UserOnlyInput)) && !waits_on_user(thread)
            }
            _ => true,
        };
        let request = thread.pending_runtime_request.as_ref();
        let request = request.filter(|_| !from_child).map(|r| r.id.clone());
        let attention = matches!(
            status,
            ThreadIndicator::Input
                | ThreadIndicator::Request
                | ThreadIndicator::Approval
                | ThreadIndicator::Failed
                | ThreadIndicator::Limited
        );
        let settled =
            status == ThreadIndicator::Idle && completed(thread) && !monitor_holds(thread);
        Moment {
            status,
            attention,
            request,
            run: thread.latest_run_id.clone(),
            settled,
            background_wake: thread.extra.get("latestRunBackgroundWake")
                == Some(&Value::Bool(true)),
        }
    }

    /// Whether the thread's Done is worth saying (`resolveBackgroundThreadRunStatus`).
    pub fn done_is_news(&self, thread: &ThreadShell) -> bool {
        thread.extra.get("latestRunStopRequested") != Some(&Value::Bool(true))
            && !work_holds(thread)
            && !monitor_holds(thread)
    }
}

/// A thread's state as the notifications see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moment {
    pub status: ThreadIndicator,
    pub attention: bool,
    /// The thread's own pending request.
    pub request: Option<String>,
    pub run: Option<String>,
    /// Idle, with its latest run completed.
    pub settled: bool,
    /// That run answers a progress wake of background work.
    pub background_wake: bool,
}
