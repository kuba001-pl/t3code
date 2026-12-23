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
use t3_protocol::common::{RunStatus, ThreadId, TurnItemId};
use t3_protocol::serde_util::Extra;
use t3_protocol::shell::{
    ProjectShell, ServerKey, ShellLocation, ShellStreamItem, ThreadShell, ThreadStatus,
};
use t3_protocol::thread::{
    AppThread, ConversationMessage, DomainEvent, DomainEventBody, ItemStatus, MessageRole,
    ProjectedTurnItem, Run, RuntimeRequest, RuntimeRequestStatus, TextDelta, TextDeltaTarget,
    ThreadProjection, ThreadSnapshot, ThreadStreamItem, TurnItem, TurnItemBody, UserInputQuestion,
};
use t3_protocol::utf16;

/// One server's place in its shell stream.
#[derive(Debug, Clone, Default)]
struct Feed {
    /// The last applied sequence; deltas at or below it are dropped.
    cursor: u64,
    /// The snapshot (or replay) has been delivered.
    synchronized: bool,
}

/// Projects and threads from the shell streams of every server the client follows. Ids are
/// unique across servers; each row says where it came from (`server`).
#[derive(Debug, Clone, Default)]
pub struct ShellState {
    feeds: HashMap<ServerKey, Feed>,
    /// In server order, one server after another.
    pub projects: Vec<ProjectShell>,
    pub threads: HashMap<ThreadId, ThreadShell>,
}

impl ShellState {
    /// Applies one shell item; `Ok(true)` when projects or threads changed. A patch this state
    /// can't apply asks for a fresh snapshot (`shellReducer.ts` `missingPatchTarget`).
    pub fn apply(&mut self, server: ServerKey, item: ShellStreamItem) -> Result<bool, NeedsResync> {
        let feed = self.feeds.entry(server).or_default();
        Ok(match item {
            ShellStreamItem::Synchronized { through_sequence } => {
                if let Some(sequence) = through_sequence {
                    feed.cursor = feed.cursor.max(sequence);
                }
                let changed = !feed.synchronized;
                feed.synchronized = true;
                changed
            }
            ShellStreamItem::SnapshotRequired => false,
            ShellStreamItem::Cursor { sequence } => {
                feed.cursor = feed.cursor.max(sequence);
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
                        *held = ProjectShell { server, ..project };
                        changed = true;
                    }
                }
                changed
            }
            ShellStreamItem::Snapshot { snapshot, .. } => {
                feed.cursor = snapshot.snapshot_sequence;
                self.hold(server, snapshot.projects, snapshot.threads);
                true
            }
            delta => {
                let Some(sequence) = delta.sequence() else {
                    return Ok(false);
                };
                if sequence <= feed.cursor {
                    return Ok(false);
                }
                feed.cursor = sequence;
                self.apply_delta(server, delta)?
            }
        })
    }

    /// Whether the server's snapshot has been delivered on its current socket.
    pub fn is_synchronized(&self, server: ServerKey) -> bool {
        self.feeds
            .get(&server)
            .is_some_and(|feed| feed.synchronized)
    }

    pub fn cursor(&self, server: ServerKey) -> u64 {
        self.feeds.get(&server).map_or(0, |feed| feed.cursor)
    }

    /// The stream was re-requested on a new socket; a fresh snapshot follows and the held rows
    /// stay until it arrives.
    pub fn resubscribed(&mut self, server: ServerKey) {
        self.feeds.insert(server, Feed::default());
    }

    /// Replaces one server's rows: with its snapshot, or, until that arrives, with rows kept from
    /// an earlier run.
    pub fn hold(
        &mut self,
        server: ServerKey,
        projects: Vec<ProjectShell>,
        threads: Vec<ThreadShell>,
    ) {
        self.threads.retain(|_, thread| thread.server != server);
        self.threads.extend(
            (threads.into_iter())
                .map(|thread| (thread.id.clone(), ThreadShell { server, ..thread })),
        );
        let at = self.projects.iter().position(|p| p.server == server);
        self.projects.retain(|project| project.server != server);
        let at = at.unwrap_or(self.projects.len());
        self.projects.splice(
            at..at,
            projects
                .into_iter()
                .map(|project| ProjectShell { server, ..project }),
        );
    }

    /// Drops everything one server sent.
    pub fn remove_server(&mut self, server: ServerKey) {
        self.feeds.remove(&server);
        self.projects.retain(|project| project.server != server);
        self.threads.retain(|_, thread| thread.server != server);
    }

    /// Only one server's rows, for a view of that server.
    pub fn of_server(&self, server: ServerKey) -> Self {
        let threads = self.threads.iter();
        Self {
            feeds: (self.feeds.get(&server).cloned())
                .map(|feed| (server, feed))
                .into_iter()
                .collect(),
            projects: (self.projects.iter())
                .filter(|project| project.server == server)
                .cloned()
                .collect(),
            threads: threads
                .filter(|(_, thread)| thread.server == server)
                .map(|(id, thread)| (id.clone(), thread.clone()))
                .collect(),
        }
    }

    fn apply_delta(
        &mut self,
        server: ServerKey,
        delta: ShellStreamItem,
    ) -> Result<bool, NeedsResync> {
        Ok(match delta {
            ShellStreamItem::ProjectUpdated { mut project, .. } => {
                project.server = server;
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
                location,
                mut thread,
                ..
            } => match location {
                ShellLocation::Active => {
                    thread.server = server;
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
                    return Ok(self.threads.remove(&thread_id).is_some());
                }
                let held = self.threads.get_mut(&thread_id).ok_or(NeedsResync)?;
                let Ok(Value::Object(mut fields)) = serde_json::to_value(&*held) else {
                    return Err(NeedsResync);
                };
                fields.extend(patch);
                let patched: ThreadShell =
                    serde_json::from_value(Value::Object(fields)).map_err(|_| NeedsResync)?;
                *held = ThreadShell { server, ..patched };
                true
            }
            ShellStreamItem::ThreadRemoved { thread_id, .. } => {
                self.threads.remove(&thread_id).is_some()
            }
            _ => false,
        })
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
    /// A guest's message is waiting to be sent or dismissed.
    Request,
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
        if guest_waiting(thread) {
            return Self::Request;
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
        matches!(self, Self::Approval | Self::Input | Self::Request)
    }
}

/// Whether a guest's message waits for the owner (`pendingGuestMessageCount`).
pub fn guest_waiting(thread: &ThreadShell) -> bool {
    thread
        .extra
        .get("pendingGuestMessageCount")
        .and_then(Value::as_u64)
        .is_some_and(|count| count > 0)
}

/// `hasUnseenCompletion`: the latest run finished (not interrupted or cancelled) after the user
/// last opened the thread. A thread never opened has nothing to compare against: not unread.
pub fn unseen_completion(thread: &ThreadShell) -> bool {
    let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
    if thread.status != ThreadStatus::Completed {
        return false;
    }
    match (field("latestRunCompletedAt"), field("lastVisitedAt")) {
        (Some(completed), Some(visited)) => completed > visited,
        _ => false,
    }
}

/// `resolveThreadActivityTimestamp`: the newest of the latest user message and the latest run's
/// requested, started and completed times, else `updatedAt`.
pub fn activity_timestamp(thread: &ThreadShell) -> &str {
    [
        "latestUserMessageAt",
        "latestRunRequestedAt",
        "latestRunStartedAt",
        "latestRunCompletedAt",
    ]
    .into_iter()
    .filter_map(|name| thread.extra.get(name).and_then(Value::as_str))
    .filter(|value| !value.is_empty())
    .max()
    .unwrap_or(&thread.updated_at)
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

/// An update did not line up with the held state (a text delta off the held text, a patch for an
/// unknown row); resubscribe for a fresh snapshot.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("thread detail out of sync; resubscribe")]
pub struct NeedsResync;

/// One thread's live state.
#[derive(Debug, Clone)]
pub struct ThreadDetail {
    pub thread: AppThread,
    pub runs: Vec<Run>,
    pub attempts: Vec<Value>,
    /// The provider's own conversations and turns, which decide how far a rewind can go.
    pub provider_threads: Vec<Value>,
    pub provider_turns: Vec<Value>,
    pub plans: Vec<Value>,
    pub provider_sessions: Vec<Value>,
    pub context_transfers: Vec<Value>,
    pub context_handoffs: Vec<Value>,
    pub runtime_requests: Vec<RuntimeRequest>,
    /// `projection.checkpoints` and `checkpointScopes`, for turn diffs (the diff panel).
    pub checkpoints: Vec<Value>,
    pub checkpoint_scopes: Vec<Value>,
    /// `projection.subagents`: what the thread started, over all its turns.
    pub subagents: Vec<Value>,
    /// The turn a provider runs by itself, in one of its own subagents: the newest root node
    /// without a run.
    pub own_turn: Option<Value>,
    /// What the user sent for turns that wait or run: a queued turn has no item yet.
    pub messages: Vec<ConversationMessage>,
    /// Every turn item received, in arrival order.
    pub items: Vec<TurnItem>,
    /// What the timeline shows, in order.
    pub rows: Vec<ProjectedTurnItem>,
    pub cursor: u64,
    pub synchronized: bool,
    /// Item id → version (see [`Self::item_version`]).
    versions: HashMap<TurnItemId, u64>,
    next_version: u64,
}

/// `isQueuedProviderThreadPlaceholder`.
fn is_queued_placeholder(provider_thread: &Value) -> bool {
    provider_thread["status"] == "not_loaded"
        && ["firstRunOrdinal", "nativeThreadRef", "providerSessionId"]
            .iter()
            .all(|name| provider_thread[*name].is_null())
}

/// Whether the message's turn has yet to end. One without a run is on its way to get it.
fn is_waited_for(message: &ConversationMessage, runs: &[Run]) -> bool {
    message.role == MessageRole::User
        && runs
            .iter()
            .rfind(|run| {
                run.user_message_id == message.id || Some(&run.id) == message.run_id.as_ref()
            })
            .is_none_or(|run| run.status.is_active())
}

fn is_own_turn(node: &Value) -> bool {
    node["kind"] == "root_turn" && node["runId"].is_null()
}

impl ThreadDetail {
    pub fn from_snapshot(snapshot: ThreadSnapshot) -> Self {
        let projection = snapshot.projection;
        let mut messages = projection.messages;
        messages.retain(|message| is_waited_for(message, &projection.runs));
        Self {
            messages,
            thread: projection.thread,
            runs: projection.runs,
            attempts: projection.attempts,
            provider_threads: projection.provider_threads,
            provider_turns: projection.provider_turns,
            plans: projection.plans,
            provider_sessions: projection.provider_sessions,
            context_transfers: projection.context_transfers,
            context_handoffs: projection.context_handoffs,
            runtime_requests: projection.runtime_requests,
            checkpoints: projection.checkpoints,
            checkpoint_scopes: projection.checkpoint_scopes,
            subagents: projection.subagents,
            own_turn: projection.nodes.into_iter().rfind(is_own_turn),
            items: projection.turn_items,
            rows: projection.visible_turn_items,
            cursor: snapshot.snapshot_sequence,
            synchronized: false,
            versions: HashMap::new(),
            next_version: 0,
        }
    }

    /// What [`Self::from_snapshot`] reads, to keep the thread on disk.
    pub fn into_snapshot(self) -> ThreadSnapshot {
        ThreadSnapshot {
            snapshot_sequence: self.cursor,
            projection: ThreadProjection {
                updated_at: self.thread.updated_at.clone(),
                thread: self.thread,
                runs: self.runs,
                attempts: self.attempts,
                nodes: self.own_turn.into_iter().collect(),
                subagents: self.subagents,
                provider_sessions: self.provider_sessions,
                provider_threads: self.provider_threads,
                provider_turns: self.provider_turns,
                runtime_requests: self.runtime_requests,
                messages: self.messages,
                plans: self.plans,
                turn_items: self.items,
                checkpoint_scopes: self.checkpoint_scopes,
                checkpoints: self.checkpoints,
                context_handoffs: self.context_handoffs,
                context_transfers: self.context_transfers,
                visible_turn_items: self.rows,
                extra: Extra::new(),
            },
            extra: Extra::new(),
        }
    }

    /// Applies one stream item to a held detail. A snapshot replaces everything.
    pub fn apply(&mut self, item: ThreadStreamItem) -> Result<ThreadChange, NeedsResync> {
        match item {
            ThreadStreamItem::Snapshot(snapshot) => {
                let next_version = self.next_version;
                *self = Self::from_snapshot(*snapshot);
                self.next_version = next_version;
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
                let runs = &self.runs;
                self.messages.retain(|message| is_waited_for(message, runs));
                let mut rows = self.recheck_visibility();
                if left_queue {
                    rows.merge(self.restore_queued_user_items(&run_id));
                }
                ThreadChange { rows, meta: true }
            }
            DomainEventBody::Other {
                event_type,
                payload,
            } if event_type == "message.updated" && payload["role"] == "user" => {
                let Ok(message) = serde_json::from_value::<ConversationMessage>(payload) else {
                    return ThreadChange::default();
                };
                if !is_waited_for(&message, &self.runs) {
                    return ThreadChange::default();
                }
                upsert_by(&mut self.messages, message, |held, new| held.id == new.id);
                ThreadChange {
                    rows: RowsChange::None,
                    meta: true,
                }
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
            } if event_type == "node.updated" => {
                let held = self.own_turn.as_ref().map(|node| &node["startedAt"]);
                // An older turn's late update doesn't take the newest one's place.
                let newest = held.is_none_or(|held| held.as_str() <= payload["startedAt"].as_str());
                if !is_own_turn(&payload) || !newest {
                    return ThreadChange::default();
                }
                self.own_turn = Some(payload);
                ThreadChange {
                    rows: RowsChange::None,
                    meta: true,
                }
            }
            DomainEventBody::Other {
                event_type,
                payload,
            } if matches!(
                event_type.as_str(),
                "checkpoint.captured"
                    | "checkpoint-scope.created"
                    | "subagent.updated"
                    | "provider-thread.updated"
                    | "provider-turn.updated"
                    | "context-handoff.updated"
                    | "plan.updated"
                    | "provider-session.attached"
                    | "provider-session.updated"
                    | "context-transfer.created"
                    | "context-transfer.updated"
            ) =>
            {
                if event_type == "provider-thread.updated"
                    && payload["appThreadId"] == self.thread.id.as_str()
                    && !is_queued_placeholder(&payload)
                {
                    self.thread.active_provider_thread_id =
                        str_field(&payload, "id").map(Into::into);
                }
                let list = match event_type.as_str() {
                    "checkpoint.captured" => &mut self.checkpoints,
                    "checkpoint-scope.created" => &mut self.checkpoint_scopes,
                    "provider-thread.updated" => &mut self.provider_threads,
                    "provider-turn.updated" => &mut self.provider_turns,
                    "context-handoff.updated" => &mut self.context_handoffs,
                    "plan.updated" => &mut self.plans,
                    "provider-session.attached" | "provider-session.updated" => {
                        &mut self.provider_sessions
                    }
                    "context-transfer.created" | "context-transfer.updated" => {
                        &mut self.context_transfers
                    }
                    _ => &mut self.subagents,
                };
                upsert_by(list, payload, |held, new| {
                    held.get("id").is_some() && held.get("id") == new.get("id")
                });
                ThreadChange {
                    rows: RowsChange::None,
                    meta: true,
                }
            }
            DomainEventBody::Other {
                event_type,
                payload,
            } if event_type == "provider-session.detached" => {
                let gone = &payload["providerSessionId"];
                self.provider_sessions.retain(|held| held["id"] != *gone);
                ThreadChange {
                    rows: RowsChange::None,
                    meta: true,
                }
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

    /// `applyOrchestrationV2ThreadTextDelta`: appends in place, so a streamed token copies no
    /// text. Messages and plans aren't held here; only their mirroring turn item is.
    fn apply_text_delta(&mut self, delta: &TextDelta) -> Result<ThreadChange, NeedsResync> {
        let (item_id, expected, updated_at, done) = match delta.target {
            TextDeltaTarget::TurnItem => (
                delta.id.as_str(),
                Expected::Any,
                delta.updated_at.as_ref(),
                delta.done == Some(true),
            ),
            TextDeltaTarget::Message => {
                let Some(mirror) = delta.mirror_item_id.as_deref() else {
                    return Ok(ThreadChange::default());
                };
                let updated_at = delta
                    .mirror_updated_at
                    .as_ref()
                    .or(delta.updated_at.as_ref());
                let expected = Expected::AssistantMessage(&delta.id);
                (mirror, expected, updated_at, delta.done == Some(true))
            }
            TextDeltaTarget::Plan => {
                let Some(mirror) = delta.mirror_item_id.as_deref() else {
                    return Ok(ThreadChange::default());
                };
                let expected = Expected::ProposedPlan(&delta.id);
                (mirror, expected, delta.mirror_updated_at.as_ref(), false)
            }
        };
        let edit = TextEdit {
            expected,
            offset: usize::try_from(delta.offset).map_err(|_| NeedsResync)?,
            chunk: &delta.chunk,
            done,
            updated_at: updated_at.unwrap_or(&delta.occurred_at),
        };
        let index = self
            .items
            .iter()
            .rposition(|item| item.base.id == item_id)
            .ok_or(NeedsResync)?;
        edit.apply(&mut self.items[index])?;
        let item = &self.items[index];
        bump(&mut self.versions, &mut self.next_version, &item.base.id);
        // Visibility doesn't depend on text or status, so the row (if any) takes the same edit.
        let Some(row) = self
            .rows
            .iter()
            .rposition(|row| row.source_item_id == item.base.id)
        else {
            return Ok(ThreadChange::default());
        };
        let row_item = &mut self.rows[row].item;
        if !mirror_append(row_item, item, edit.chunk) {
            *row_item = item.clone();
        }
        Ok(ThreadChange {
            rows: RowsChange::Splice {
                old: row..row + 1,
                new_len: 1,
            },
            meta: false,
        })
    }

    fn upsert_item(&mut self, item: TurnItem) -> RowsChange {
        self.touch(&item.base.id);
        // Only a `run_interrupt_result` looks at other items, and only at interrupt requests.
        let visible = is_visible(&item, &self.runs, &self.attempts, &self.items);
        let held = self
            .items
            .iter()
            .rposition(|held| held.base.id == item.base.id);
        if !visible {
            let id = item.base.id.clone();
            match held {
                Some(index) => self.items[index] = item,
                None => self.items.push(item),
            }
            return self.remove_row(&id);
        }
        match held {
            Some(index) => self.items[index] = item.clone(),
            None => self.items.push(item.clone()),
        }
        self.upsert_row(item)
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

    /// The newest run doing work, waiting on the user included (`threadExecution.ts`
    /// `ACTIVITY_RUN_STATUSES`): the live run the timeline and its timer follow, and what Stop
    /// interrupts (`interruptThreadTurn` picks the newest run in this set). A queued follow-up
    /// is not in it.
    pub fn activity_run(&self) -> Option<&Run> {
        self.newest_run(|status| {
            matches!(
                status,
                RunStatus::Preparing
                    | RunStatus::Starting
                    | RunStatus::Running
                    | RunStatus::Waiting
            )
        })
    }

    /// The newest run that can be interrupted right now (`INTERRUPTIBLE_RUN_STATUSES`, the TS
    /// runtime's `activeRunId`): not waiting on the user, not queued.
    pub fn interruptible_run(&self) -> Option<&Run> {
        self.newest_run(|status| {
            matches!(
                status,
                RunStatus::Preparing | RunStatus::Starting | RunStatus::Running
            )
        })
    }

    fn newest_run(&self, wanted: impl Fn(RunStatus) -> bool) -> Option<&Run> {
        self.runs
            .iter()
            .filter(|run| wanted(run.status))
            .max_by_key(|run| run.ordinal)
    }

    /// Bumped whenever the item changes, so a view can tell which rows to redraw.
    pub fn item_version(&self, item_id: &str) -> u64 {
        self.versions.get(item_id).copied().unwrap_or(0)
    }

    fn touch(&mut self, item_id: &str) {
        bump(&mut self.versions, &mut self.next_version, item_id);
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

fn bump(versions: &mut HashMap<TurnItemId, u64>, next: &mut u64, item_id: &str) {
    *next += 1;
    match versions.get_mut(item_id) {
        Some(version) => *version = *next,
        None => {
            versions.insert(item_id.to_owned(), *next);
        }
    }
}

fn streamed_text(body: &mut TurnItemBody) -> Option<(&mut String, &mut bool)> {
    match body {
        TurnItemBody::AssistantMessage {
            text, streaming, ..
        }
        | TurnItemBody::Reasoning {
            text, streaming, ..
        }
        | TurnItemBody::ProposedPlan {
            markdown: text,
            streaming,
            ..
        } => Some((text, streaming)),
        _ => None,
    }
}

/// Gives `row` (a copy of `item` before `chunk` was appended to it) the same append, without
/// re-measuring the text; `false` when the copy had drifted.
fn mirror_append(row: &mut TurnItem, item: &TurnItem, chunk: &str) -> bool {
    let (text, streaming) = match &item.body {
        TurnItemBody::AssistantMessage {
            text, streaming, ..
        }
        | TurnItemBody::Reasoning {
            text, streaming, ..
        }
        | TurnItemBody::ProposedPlan {
            markdown: text,
            streaming,
            ..
        } => (text, *streaming),
        _ => return false,
    };
    let Some((row_text, row_streaming)) = streamed_text(&mut row.body) else {
        return false;
    };
    if row_text.len() + chunk.len() != text.len() || !text.starts_with(row_text.as_str()) {
        return false;
    }
    row_text.push_str(chunk);
    *row_streaming = streaming;
    row.base.status = item.base.status;
    row.base.updated_at.clone_from(&item.base.updated_at);
    row.base.completed_at.clone_from(&item.base.completed_at);
    true
}

/// What a text delta may extend.
#[derive(Clone, Copy)]
enum Expected<'a> {
    Any,
    AssistantMessage(&'a str),
    ProposedPlan(&'a str),
}

/// One validated append (`applyTurnItemTextDelta`).
struct TextEdit<'a> {
    expected: Expected<'a>,
    offset: usize,
    chunk: &'a str,
    done: bool,
    updated_at: &'a str,
}

impl TextEdit<'_> {
    fn apply(&self, item: &mut TurnItem) -> Result<(), NeedsResync> {
        let (text, streaming) = match (&mut item.body, self.expected) {
            (
                TurnItemBody::AssistantMessage {
                    text,
                    streaming,
                    message_id,
                    ..
                },
                Expected::Any | Expected::AssistantMessage(_),
            ) => {
                if let Expected::AssistantMessage(id) = self.expected
                    && id != message_id
                {
                    return Err(NeedsResync);
                }
                (text, streaming)
            }
            (
                TurnItemBody::Reasoning {
                    text, streaming, ..
                },
                Expected::Any,
            ) => (text, streaming),
            (
                TurnItemBody::ProposedPlan {
                    markdown,
                    streaming,
                    plan_id,
                    ..
                },
                Expected::Any | Expected::ProposedPlan(_),
            ) => {
                if let Expected::ProposedPlan(id) = self.expected
                    && id != plan_id
                {
                    return Err(NeedsResync);
                }
                (markdown, streaming)
            }
            _ => return Err(NeedsResync),
        };
        if !*streaming || item.base.status != ItemStatus::Running {
            return Err(NeedsResync);
        }
        utf16::apply_text_delta(text, self.offset, self.chunk).map_err(|_| NeedsResync)?;
        if self.done {
            *streaming = false;
            item.base.status = ItemStatus::Completed;
            item.base.completed_at = Some(self.updated_at.to_owned());
        }
        self.updated_at.clone_into(&mut item.base.updated_at);
        Ok(())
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
            && candidate.base.status != ItemStatus::Cancelled
            && candidate.base.run_id.as_deref() == Some(run_id)
    })
}

/// One question's draft answer (`PendingUserInputDraftAnswer`): the options checked and the text
/// typed for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftAnswer {
    pub selected: Vec<String>,
    pub custom: String,
}

fn question_flag(question: &UserInputQuestion, name: &str) -> Option<bool> {
    question.extra.get(name).and_then(Value::as_bool)
}

/// `resolvePendingUserInputOptionValue`: an option value matches exactly; a label matches only
/// options without a value.
fn option_value(question: &UserInputQuestion, value: &str) -> Option<String> {
    if question
        .options
        .iter()
        .any(|option| option.value.as_deref() == Some(value))
    {
        return Some(value.to_owned());
    }
    let label = value.trim();
    (!label.is_empty()
        && question
            .options
            .iter()
            .any(|option| option.value.is_none() && option.label.trim() == label))
    .then(|| label.to_owned())
}

/// `normalizeSelectedOptionValues`: offered options only, deduplicated, in selection order.
fn selected_values(question: &UserInputQuestion, selected: &[String]) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    for value in selected
        .iter()
        .filter_map(|value| option_value(question, value))
    {
        if !values.contains(&value) {
            values.push(value);
        }
    }
    values
}

/// `resolvePendingUserInputAnswer` (`client-runtime/src/state/pendingUserInput.ts`): the answer
/// to submit for one question (a string, or an array for multi-select), or `None` while it is
/// unanswered. Typed text wins over a checked option.
pub fn resolve_answer(question: &UserInputQuestion, draft: Option<&DraftAnswer>) -> Option<Value> {
    let multi = question.multi_select == Some(true);
    let required = question_flag(question, "required");
    let min_selections = question.extra.get("minSelections").and_then(Value::as_u64);
    let selections_required = multi && required == Some(true) && min_selections.is_some();
    let custom = if question_flag(question, "allowCustomAnswer") == Some(false) {
        None
    } else if question.extra.contains_key("initialAnswer") {
        draft.map(|draft| draft.custom.clone())
    } else {
        draft
            .map(|draft| draft.custom.trim())
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    if let Some(custom) = &custom
        && !custom.is_empty()
        && !selections_required
    {
        return Some(Value::String(custom.clone()));
    }
    if required == Some(false) && question.options.is_empty() {
        return Some(Value::String(String::new()));
    }
    let selected = selected_values(question, draft.map_or(&[][..], |draft| &draft.selected));
    let fallback = custom.map(Value::String);
    if multi {
        if selected.is_empty() {
            // Checking nothing answers "none of these" unless a choice is required.
            return if selections_required {
                None
            } else {
                fallback.or_else(|| (required != Some(true)).then(|| Value::Array(Vec::new())))
            };
        }
        return (selected.len() as u64 >= min_selections.unwrap_or(1))
            .then(|| Value::Array(selected.into_iter().map(Value::String).collect()));
    }
    selected.into_iter().next().map(Value::String).or(fallback)
}

/// `buildPendingUserInputAnswers`: every answer keyed by question id, or `None` while one still
/// needs an answer. An optional question left blank gets no entry.
pub fn build_answers(
    questions: &[UserInputQuestion],
    drafts: &HashMap<String, DraftAnswer>,
) -> Option<serde_json::Map<String, Value>> {
    let mut answers = serde_json::Map::new();
    for question in questions {
        match resolve_answer(question, drafts.get(&question.id)) {
            Some(answer) => {
                answers.insert(question.id.clone(), answer);
            }
            None if question_flag(question, "required") == Some(false) => {}
            None => return None,
        }
    }
    Some(answers)
}

/// `togglePendingUserInputOptionSelection`: checks or unchecks a multi-select option, or picks a
/// single-select one. Picking clears the typed text.
pub fn toggle_option(question: &UserInputQuestion, draft: &mut DraftAnswer, value: &str) -> bool {
    let Some(value) = option_value(question, value) else {
        return false;
    };
    draft.custom.clear();
    if question.multi_select == Some(true) {
        let mut selected = selected_values(question, &draft.selected);
        match selected.iter().position(|held| *held == value) {
            Some(index) => {
                selected.remove(index);
            }
            None => selected.push(value),
        }
        draft.selected = selected;
    } else {
        draft.selected = vec![value];
    }
    true
}

/// `setPendingUserInputCustomAnswer`: typing text over a choice drops the choice.
pub fn set_custom_answer(question: &UserInputQuestion, draft: &mut DraftAnswer, text: &str) {
    if question_flag(question, "allowCustomAnswer") == Some(false) {
        return;
    }
    if question.extra.contains_key("initialAnswer") || !text.trim().is_empty() {
        draft.selected.clear();
    } else {
        draft.selected = selected_values(question, &draft.selected);
    }
    text.clone_into(&mut draft.custom);
}

/// `isPendingUserInputOptionSelected`: typed text unchecks every option.
pub fn is_option_selected(
    question: &UserInputQuestion,
    draft: Option<&DraftAnswer>,
    value: &str,
) -> bool {
    let Some(draft) = draft else {
        return false;
    };
    if question_flag(question, "allowCustomAnswer") != Some(false)
        && !draft.custom.trim().is_empty()
    {
        return false;
    }
    option_value(question, value)
        .is_some_and(|value| selected_values(question, &draft.selected).contains(&value))
}
