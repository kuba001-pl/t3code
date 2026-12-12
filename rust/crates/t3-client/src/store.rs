//! Plain client state built from the shell and thread streams.
//!
//! [`ShellState`] holds projects and thread rows from `orchestration.subscribeShell`;
//! [`ThreadDetail`] holds one thread's runs, runtime requests, turn items and timeline rows from
//! `orchestration.subscribeThread`. Both are synchronous and UI-free: a client decodes stream
//! items wherever it likes and applies them here. Each `apply` reports what changed, so a view
//! can redraw only the rows that did.
//!
//! The timeline follows the TS client (`client-runtime/src/state/orchestrationV2Projection.ts`
//! and `shared/src/orchestrationV2Timeline.ts`): rows start as the snapshot's `visibleTurnItems`;
//! a `turn-item.updated` replaces its row in place or inserts it by ordinal; run and attempt
//! updates re-check which rows are visible.

use std::collections::HashMap;
use std::ops::Range;

use serde_json::Value;
use t3_protocol::common::{RunStatus, ThreadId};
use t3_protocol::shell::{ProjectShell, ShellLocation, ShellStreamItem, ThreadShell, ThreadStatus};
use t3_protocol::thread::{
    AppThread, DomainEvent, DomainEventBody, ProjectedTurnItem, Run, RuntimeRequest,
    RuntimeRequestStatus, TextDelta, TextDeltaTarget, ThreadSnapshot, ThreadStreamItem, TurnItem,
    TurnItemBody,
};
use t3_protocol::utf16;

/// Projects and threads from the shell stream.
#[derive(Debug, Clone, Default)]
pub struct ShellState {
    /// The last applied sequence; deltas at or below it are dropped.
    pub cursor: u64,
    /// The snapshot (or replay) has been delivered.
    pub synchronized: bool,
    /// In server order.
    pub projects: Vec<ProjectShell>,
    pub threads: HashMap<ThreadId, ThreadShell>,
}

impl ShellState {
    /// Applies one shell item; `true` when projects or threads changed.
    pub fn apply(&mut self, item: ShellStreamItem) -> bool {
        match item {
            ShellStreamItem::Synchronized { through_sequence } => {
                if let Some(sequence) = through_sequence {
                    self.cursor = self.cursor.max(sequence);
                }
                let changed = !self.synchronized;
                self.synchronized = true;
                changed
            }
            ShellStreamItem::SnapshotRequired => false,
            ShellStreamItem::Cursor { sequence } => {
                self.cursor = self.cursor.max(sequence);
                false
            }
            ShellStreamItem::Snapshot {
                snapshot,
                resolved_repository_identity_roots: Some(_),
                ..
            } => {
                // Metadata-only enrichment: refresh the projects it names, add no rows.
                let mut changed = false;
                for project in snapshot.projects {
                    if let Some(held) = self.projects.iter_mut().find(|p| p.id == project.id) {
                        *held = project;
                        changed = true;
                    }
                }
                changed
            }
            ShellStreamItem::Snapshot { snapshot, .. } => {
                self.cursor = snapshot.snapshot_sequence;
                self.projects = snapshot.projects;
                self.threads = snapshot
                    .threads
                    .into_iter()
                    .map(|thread| (thread.id.clone(), thread))
                    .collect();
                true
            }
            delta => {
                let Some(sequence) = delta.sequence() else {
                    return false;
                };
                if sequence <= self.cursor {
                    return false;
                }
                self.cursor = sequence;
                self.apply_delta(delta)
            }
        }
    }

    /// The stream was re-requested on a new socket; a fresh snapshot follows.
    pub fn resubscribed(&mut self) {
        self.synchronized = false;
        self.cursor = 0;
    }

    fn apply_delta(&mut self, delta: ShellStreamItem) -> bool {
        match delta {
            ShellStreamItem::ProjectUpdated { project, .. } => {
                match self.projects.iter_mut().find(|p| p.id == project.id) {
                    Some(held) => *held = *project,
                    None => self.projects.push(*project),
                }
                true
            }
            ShellStreamItem::ProjectRemoved { project_id, .. } => {
                let before = self.projects.len();
                self.projects.retain(|p| p.id != project_id);
                before != self.projects.len()
            }
            ShellStreamItem::ThreadUpdated {
                location, thread, ..
            } => match location {
                ShellLocation::Active => {
                    self.threads.insert(thread.id.clone(), *thread);
                    true
                }
                ShellLocation::Archive => self.threads.remove(&thread.id).is_some(),
            },
            ShellStreamItem::ThreadPatched {
                location,
                thread_id,
                patch,
                ..
            } => {
                if location == ShellLocation::Archive {
                    return self.threads.remove(&thread_id).is_some();
                }
                let Some(held) = self.threads.get_mut(&thread_id) else {
                    return false;
                };
                let Ok(Value::Object(mut fields)) = serde_json::to_value(&*held) else {
                    return false;
                };
                fields.extend(patch);
                match serde_json::from_value(Value::Object(fields)) {
                    Ok(patched) => {
                        *held = patched;
                        true
                    }
                    Err(_) => false,
                }
            }
            ShellStreamItem::ThreadRemoved { thread_id, .. } => {
                self.threads.remove(&thread_id).is_some()
            }
            _ => false,
        }
    }

    /// A project's sidebar threads, most recently updated first.
    pub fn project_threads(&self, project_id: &str) -> Vec<&ThreadShell> {
        let mut threads: Vec<&ThreadShell> = self
            .threads
            .values()
            .filter(|thread| {
                thread.project_id == project_id
                    && thread.is_listed()
                    && thread.archived_at.is_none()
                    && thread.deleted_at.is_none()
            })
            .collect();
        threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));
        threads
    }
}

/// What a sidebar row shows for a thread (`client-runtime/src/state/threadStatus.ts`), in
/// priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadIndicator {
    /// An approval is waiting on the user.
    Approval,
    /// A question is waiting on the user.
    Input,
    Preparing,
    Working,
    Failed,
    /// Finished since the user last opened it.
    Done,
    Idle,
}

impl ThreadIndicator {
    pub fn of(thread: &ThreadShell) -> Self {
        if let Some(request) = &thread.pending_runtime_request {
            match request.kind.as_str() {
                "user_input" => return Self::Input,
                "dynamic_tool_call" | "auth_refresh" => {}
                _ => return Self::Approval,
            }
        }
        match thread.status {
            ThreadStatus::Preparing => Self::Preparing,
            ThreadStatus::Queued
            | ThreadStatus::Starting
            | ThreadStatus::Running
            | ThreadStatus::Waiting => Self::Working,
            ThreadStatus::Failed => Self::Failed,
            ThreadStatus::Completed if unseen_completion(thread) => Self::Done,
            _ => Self::Idle,
        }
    }

    /// The user has to act.
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Approval | Self::Input)
    }
}

fn unseen_completion(thread: &ThreadShell) -> bool {
    let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
    match (field("latestRunCompletedAt"), field("lastVisitedAt")) {
        (Some(completed), Some(visited)) => completed > visited,
        (Some(_), None) => true,
        _ => false,
    }
}

/// How the timeline rows changed, in terms a virtual list can splice.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RowsChange {
    #[default]
    None,
    /// Rows `old` (positions before the change) became `new_len` rows.
    Splice { old: Range<usize>, new_len: usize },
    /// Re-read every row.
    Reset,
}

impl RowsChange {
    /// Folds a later change (in positions after this one) into one splice covering both.
    pub fn merge(&mut self, next: RowsChange) {
        *self = match (std::mem::take(self), next) {
            (current, RowsChange::None) => current,
            (RowsChange::None, next) => next,
            (
                RowsChange::Splice {
                    old: a,
                    new_len: an,
                },
                RowsChange::Splice {
                    old: b,
                    new_len: bn,
                },
            ) => {
                let a_end_new = a.start + an;
                let a_delta = an as isize - a.len() as isize;
                let b_delta = bn as isize - b.len() as isize;
                // Map `b` back to positions before `a`; positions inside `a`'s rows widen to it.
                let b_start = if b.start < a.start {
                    b.start
                } else if b.start < a_end_new {
                    a.start
                } else {
                    (b.start as isize - a_delta) as usize
                };
                let b_end = if b.end <= a.start {
                    b.end
                } else if b.end <= a_end_new {
                    a.end
                } else {
                    (b.end as isize - a_delta) as usize
                };
                let start = a.start.min(b_start);
                let end = a.end.max(b_end);
                let new_len = (end - start) as isize + a_delta + b_delta;
                RowsChange::Splice {
                    old: start..end,
                    new_len: new_len.max(0) as usize,
                }
            }
            _ => RowsChange::Reset,
        };
    }
}

/// What one applied thread item changed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ThreadChange {
    pub rows: RowsChange,
    /// The thread record, runs or requests changed (header, composer, cards).
    pub meta: bool,
}

impl ThreadChange {
    pub fn is_empty(&self) -> bool {
        self.rows == RowsChange::None && !self.meta
    }

    pub fn merge(&mut self, next: ThreadChange) {
        self.rows.merge(next.rows);
        self.meta |= next.meta;
    }
}

/// A text delta did not line up with the held text; resubscribe for a fresh snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("thread detail out of sync; resubscribe")]
pub struct NeedsResync;

/// One thread's live state.
#[derive(Debug, Clone)]
pub struct ThreadDetail {
    pub thread: AppThread,
    pub runs: Vec<Run>,
    pub attempts: Vec<Value>,
    pub runtime_requests: Vec<RuntimeRequest>,
    /// Every turn item received, in arrival order.
    pub items: Vec<TurnItem>,
    /// What the timeline shows, in order.
    pub rows: Vec<ProjectedTurnItem>,
    pub cursor: u64,
    pub synchronized: bool,
}

impl ThreadDetail {
    pub fn from_snapshot(snapshot: ThreadSnapshot) -> Self {
        let projection = snapshot.projection;
        Self {
            thread: projection.thread,
            runs: projection.runs,
            attempts: projection.attempts,
            runtime_requests: projection.runtime_requests,
            items: projection.turn_items,
            rows: projection.visible_turn_items,
            cursor: snapshot.snapshot_sequence,
            synchronized: false,
        }
    }

    /// Applies one stream item to a held detail. A snapshot replaces everything.
    pub fn apply(&mut self, item: ThreadStreamItem) -> Result<ThreadChange, NeedsResync> {
        match item {
            ThreadStreamItem::Snapshot(snapshot) => {
                *self = Self::from_snapshot(*snapshot);
                Ok(ThreadChange {
                    rows: RowsChange::Reset,
                    meta: true,
                })
            }
            ThreadStreamItem::Synchronized => {
                self.synchronized = true;
                Ok(ThreadChange {
                    rows: RowsChange::None,
                    meta: true,
                })
            }
            ThreadStreamItem::Event { sequence, event } => {
                if sequence <= self.cursor {
                    return Ok(ThreadChange::default());
                }
                self.cursor = sequence;
                Ok(self.apply_event(*event))
            }
            ThreadStreamItem::TextDelta(delta) => {
                if delta.sequence <= self.cursor {
                    return Ok(ThreadChange::default());
                }
                self.cursor = delta.sequence;
                self.apply_text_delta(&delta)
            }
        }
    }

    fn apply_event(&mut self, event: DomainEvent) -> ThreadChange {
        if event.thread_id != self.thread.id {
            return ThreadChange::default();
        }
        if let Some(Ok(thread)) = event.app_thread() {
            self.thread = thread;
            return ThreadChange {
                rows: RowsChange::None,
                meta: true,
            };
        }
        match event.body {
            DomainEventBody::TurnItemUpdated(item) => ThreadChange {
                rows: self.upsert_item(item),
                meta: false,
            },
            DomainEventBody::RunCreated(run) | DomainEventBody::RunUpdated(run) => {
                let was_queued = self
                    .runs
                    .iter()
                    .find(|held| held.id == run.id)
                    .is_some_and(|held| held.status == RunStatus::Queued);
                let left_queue = was_queued && run.status != RunStatus::Queued;
                let run_id = run.id.clone();
                upsert_by(&mut self.runs, run, |held, new| held.id == new.id);
                let mut rows = self.recheck_visibility();
                if left_queue {
                    rows.merge(self.restore_queued_user_items(&run_id));
                }
                ThreadChange { rows, meta: true }
            }
            DomainEventBody::RuntimeRequestUpdated(request) => {
                let rows = self.rows_for_request(&request.id);
                upsert_by(&mut self.runtime_requests, request, |held, new| {
                    held.id == new.id
                });
                ThreadChange { rows, meta: true }
            }
            DomainEventBody::Other {
                event_type,
                payload,
            } if event_type == "run-attempt.created" || event_type == "run-attempt.updated" => {
                upsert_by(&mut self.attempts, payload, |held, new| {
                    held.get("id").is_some() && held.get("id") == new.get("id")
                });
                ThreadChange {
                    rows: self.recheck_visibility(),
                    meta: false,
                }
            }
            _ => ThreadChange::default(),
        }
    }

    fn apply_text_delta(&mut self, delta: &TextDelta) -> Result<ThreadChange, NeedsResync> {
        let item_id = match delta.target {
            TextDeltaTarget::TurnItem => Some(delta.id.as_str()),
            TextDeltaTarget::Message | TextDeltaTarget::Plan => delta.mirror_item_id.as_deref(),
        };
        let Some(item_id) = item_id else {
            return Ok(ThreadChange::default());
        };
        let Some(index) = self.items.iter().rposition(|item| item.base.id == item_id) else {
            return Err(NeedsResync);
        };
        let mut item = self.items[index].clone();
        let (text, streaming) = match &mut item.body {
            TurnItemBody::AssistantMessage {
                text, streaming, ..
            }
            | TurnItemBody::Reasoning {
                text, streaming, ..
            } => (text, streaming),
            TurnItemBody::ProposedPlan {
                markdown,
                streaming,
                ..
            } => (markdown, streaming),
            _ => return Err(NeedsResync),
        };
        if !*streaming {
            return Err(NeedsResync);
        }
        let offset = usize::try_from(delta.offset).map_err(|_| NeedsResync)?;
        utf16::apply_text_delta(text, offset, &delta.chunk).map_err(|_| NeedsResync)?;
        if delta.done == Some(true) {
            *streaming = false;
        }
        if let Some(updated_at) = delta
            .mirror_updated_at
            .as_ref()
            .or(delta.updated_at.as_ref())
        {
            item.base.updated_at = updated_at.clone();
        }
        Ok(ThreadChange {
            rows: self.upsert_item(item),
            meta: false,
        })
    }

    fn upsert_item(&mut self, item: TurnItem) -> RowsChange {
        match self
            .items
            .iter()
            .rposition(|held| held.base.id == item.base.id)
        {
            Some(index) => self.items[index] = item.clone(),
            None => self.items.push(item.clone()),
        }
        if is_visible(&item, &self.runs, &self.attempts, &self.items) {
            self.upsert_row(item)
        } else {
            self.remove_row(&item.base.id)
        }
    }

    fn upsert_row(&mut self, item: TurnItem) -> RowsChange {
        let existing = self
            .rows
            .iter()
            .rposition(|row| row.source_item_id == item.base.id);
        if let Some(index) = existing {
            let row = &self.rows[index];
            if row.visibility == "local" && row.item.base.ordinal == item.base.ordinal {
                self.rows[index].item = item;
                return RowsChange::Splice {
                    old: index..index + 1,
                    new_len: 1,
                };
            }
        }
        let row = ProjectedTurnItem {
            position: 0,
            visibility: "local".into(),
            source_thread_id: item.base.thread_id.clone(),
            source_item_id: item.base.id.clone(),
            item,
        };
        if let Some(index) = existing {
            self.rows.remove(index);
        }
        let insertion = self
            .rows
            .iter()
            .position(|held| {
                held.visibility == "local"
                    && (held.item.base.ordinal > row.item.base.ordinal
                        || (held.item.base.ordinal == row.item.base.ordinal
                            && held.item.base.id > row.item.base.id))
            })
            .unwrap_or(self.rows.len());
        self.rows.insert(insertion, row);
        renumber(&mut self.rows);
        match existing {
            None => RowsChange::Splice {
                old: insertion..insertion,
                new_len: 1,
            },
            Some(_) => RowsChange::Reset,
        }
    }

    fn remove_row(&mut self, item_id: &str) -> RowsChange {
        let Some(index) = self
            .rows
            .iter()
            .position(|row| row.source_item_id == item_id)
        else {
            return RowsChange::None;
        };
        self.rows.remove(index);
        renumber(&mut self.rows);
        RowsChange::Splice {
            old: index..index + 1,
            new_len: 0,
        }
    }

    /// Drops local rows that a run or attempt change hid.
    fn recheck_visibility(&mut self) -> RowsChange {
        let before = self.rows.len();
        let (runs, attempts, items) = (&self.runs, &self.attempts, &self.items);
        self.rows.retain(|row| {
            row.visibility != "local" || is_visible(&row.item, runs, attempts, items)
        });
        if self.rows.len() == before {
            RowsChange::None
        } else {
            renumber(&mut self.rows);
            RowsChange::Reset
        }
    }

    /// A queued user message shows once its run leaves the queue.
    fn restore_queued_user_items(&mut self, run_id: &str) -> RowsChange {
        let queued: Vec<TurnItem> = self
            .items
            .iter()
            .filter(|item| {
                item.base.run_id.as_deref() == Some(run_id)
                    && matches!(&item.body, TurnItemBody::UserMessage { input_intent, .. } if input_intent == "queued_turn")
            })
            .cloned()
            .collect();
        let mut change = RowsChange::None;
        for item in queued {
            if is_visible(&item, &self.runs, &self.attempts, &self.items) {
                change.merge(self.upsert_row(item));
            }
        }
        change
    }

    fn rows_for_request(&self, request_id: &str) -> RowsChange {
        let mut change = RowsChange::None;
        for (index, row) in self.rows.iter().enumerate() {
            if item_request_id(&row.item) == Some(request_id) {
                change.merge(RowsChange::Splice {
                    old: index..index + 1,
                    new_len: 1,
                });
            }
        }
        change
    }

    /// The newest run that has not finished: what the stop button interrupts.
    pub fn active_run(&self) -> Option<&Run> {
        self.runs
            .iter()
            .filter(|run| run.status.is_active())
            .max_by_key(|run| run.ordinal)
    }

    pub fn runtime_request(&self, id: &str) -> Option<&RuntimeRequest> {
        self.runtime_requests
            .iter()
            .find(|request| request.id == id)
    }

    /// Whether an approval or question item can still be answered.
    pub fn is_pending(&self, request_id: &str) -> bool {
        self.runtime_request(request_id)
            .is_some_and(|request| request.status == RuntimeRequestStatus::Pending)
    }

    /// The oldest pending question with its item, for the composer's question card.
    pub fn pending_question(&self) -> Option<(&RuntimeRequest, &TurnItem)> {
        self.pending_cards()
            .find(|(request, _)| request.is_question())
    }

    /// Pending approvals and questions that have their item, oldest first.
    pub fn pending_cards(&self) -> impl Iterator<Item = (&RuntimeRequest, &TurnItem)> {
        self.runtime_requests
            .iter()
            .filter(|request| request.status == RuntimeRequestStatus::Pending)
            .filter_map(|request| {
                self.items
                    .iter()
                    .rev()
                    .find(|item| item_request_id(item) == Some(request.id.as_str()))
                    .map(|item| (request, item))
            })
    }
}

/// The request an approval or question item belongs to.
pub fn item_request_id(item: &TurnItem) -> Option<&str> {
    match &item.body {
        TurnItemBody::ApprovalRequest { request_id, .. }
        | TurnItemBody::UserInputRequest { request_id, .. } => Some(request_id.as_str()),
        _ => None,
    }
}

fn renumber(rows: &mut [ProjectedTurnItem]) {
    for (position, row) in rows.iter_mut().enumerate() {
        row.position = position as u64;
    }
}

fn upsert_by<T>(list: &mut Vec<T>, value: T, same: impl Fn(&T, &T) -> bool) {
    match list.iter_mut().find(|held| same(held, &value)) {
        Some(held) => *held = value,
        None => list.push(value),
    }
}

fn str_field<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(Value::as_str)
}

/// `isOrchestrationV2TurnItemVisible` (`shared/src/orchestrationV2Timeline.ts`).
fn is_visible(item: &TurnItem, runs: &[Run], attempts: &[Value], items: &[TurnItem]) -> bool {
    let run = item
        .base
        .run_id
        .as_deref()
        .and_then(|id| runs.iter().find(|run| run.id == id));
    if run.is_some_and(|run| run.status == RunStatus::RolledBack) {
        return false;
    }
    // A run that started received its queued input, even if recovery cancelled it later.
    let held = run.is_some_and(|run| {
        run.status == RunStatus::Queued
            || (run.status == RunStatus::Cancelled && run.started_at.is_none())
    });
    if held
        && matches!(&item.body, TurnItemBody::UserMessage { input_intent, .. } if input_intent == "queued_turn")
    {
        return false;
    }
    if item.body.type_name() != "run_interrupt_result" {
        return true;
    }
    let (Some(run_id), Some(node_id)) = (&item.base.run_id, &item.base.node_id) else {
        return true;
    };
    let superseded = attempts.iter().any(|attempt| {
        str_field(attempt, "runId") == Some(run_id)
            && str_field(attempt, "rootNodeId") == Some(node_id)
            && str_field(attempt, "status") == Some("superseded")
    });
    if !superseded {
        return true;
    }
    // Paired stop-then-steer results show; a plain steer's result does not.
    items.iter().any(|candidate| {
        candidate.body.type_name() == "run_interrupt_request"
            && candidate.base.status != t3_protocol::thread::ItemStatus::Cancelled
            && candidate.base.run_id.as_deref() == Some(run_id)
    })
}
