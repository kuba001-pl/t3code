//! Turns a thread's visible turn items into timeline rows the way the web app does
//! (`components/chat/MessagesTimeline.logic.ts`): work entries of one run group under a summary,
//! a finished run folds behind "Worked for …", and the live run's newest work is one row.
//!
//! Pure and cheap: rows hold indexes into `ThreadDetail::rows`, so re-deriving clones no text.
//! [`Timeline`] re-derives only from the run an update touched (a streamed token re-derives the
//! live run, not the thread) and [`diff`] turns that into one list splice.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use t3_client::store::{ThreadDetail, item_request_id};
use t3_client::t3_protocol::common::RunStatus;
use t3_client::t3_protocol::thread::{Run, TurnItem, TurnItemBody};

use crate::i18n::t;
use crate::time;
use crate::work_log::replies::{self, Entry, Reply};
use crate::work_log::{self, Phase};

/// Work entries behind one row.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Group {
    /// The key it is open under.
    pub key: String,
    pub entries: Vec<usize>,
    pub open: bool,
    /// The entries whose own detail is open.
    pub opened: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Row {
    User(usize),
    Assistant(usize),
    /// "Working for {timer}" under the live run's prompt.
    Working {
        started_at: Option<String>,
    },
    /// A finished run's work, folded: "Worked for 5.2s".
    Fold {
        key: String,
        label: String,
        /// When its turn, or the steer it follows, was sent.
        sent: String,
        expanded: bool,
        /// The stretch of detail rows with the ones it hides.
        hides: Range<usize>,
    },
    /// One work entry on its own line; `lone` when it is a call no group took.
    Entry {
        item: usize,
        lone: bool,
        open: bool,
    },
    /// Several entries under a summary ("Ran 2 commands and read 1 file").
    Group {
        group: Group,
        summary: String,
        icon: &'static str,
    },
    /// What the live run is doing, over everything since its last reply.
    Live {
        group: Group,
        shown: usize,
        thought: Option<usize>,
        active: bool,
    },
    /// The pictures the work above it opened, each by the first call that did; `true` while the
    /// call still runs and its file may not be there yet.
    Images(Vec<(usize, bool)>),
    /// An app a tool of the work above it came with.
    App(usize),
    /// What a run did before a steer cut it off, folded.
    Attempt {
        key: String,
        expanded: bool,
        hides: Range<usize>,
    },
    /// A divider: a fork, a handoff or a compaction.
    Event(usize),
    /// Subagents started together.
    Subagents {
        items: Vec<usize>,
        open: bool,
    },
    Plan {
        item: usize,
        open: bool,
    },
    /// A thread the turn started, again under its answer.
    Created(usize),
    /// A pending approval card.
    Approval(usize),
    /// "Run interrupted Stopped by user".
    Interrupted(usize),
    /// The footer (copy, fork, reply, time) of a run's last reply, after its work rows.
    Meta(usize),
    /// Brain row while the run has nothing else live to show, with the work whose last call failed.
    Thinking {
        label: Option<String>,
        group: Option<Group>,
    },
}

/// The key an entry's detail is open under.
pub fn entry_key(item: &TurnItem) -> String {
    format!("entry:{}", item.base.id)
}

/// The key a group of subagents is open under, by its first.
pub fn subagents_key(item: &TurnItem) -> String {
    format!("subagents:{}", item.base.id)
}

pub fn plan_key(item: &TurnItem) -> String {
    format!("plan:{}", item.base.id)
}

/// What [`derive`] needs besides the detail.
pub struct Context<'a> {
    pub expanded: &'a HashSet<String>,
    pub tool_calls: ToolCalls,
}

/// The "Tool calls in chat" setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolCalls {
    #[default]
    All,
    /// Failures stay.
    HideSuccessful,
    HideAll,
    /// Only final answers.
    Zen,
}

impl ToolCalls {
    /// `workEntryHiddenByToolCallVisibility`.
    fn hides(self, item: &TurnItem) -> bool {
        let tool = matches!(
            work_log::kind(item),
            "command_execution" | "file_change" | "file_search" | "web_search" | "dynamic_tool"
        );
        match self {
            Self::All => false,
            Self::HideSuccessful => tool && work_log::phase(item) == Phase::Completed,
            Self::HideAll => tool,
            // `workShownAsFinalAnswerOnly`: errors stay.
            Self::Zen => work_log::phase(item) != Phase::Failed || tool,
        }
    }
}

/// `turnItemIsWorkspacePreparation`: the "Preparing workspace" step the web app hides unless
/// it carries deferred work.
fn is_workspace_preparation(item: &TurnItem) -> bool {
    match &item.body {
        TurnItemBody::CommandExecution { input, extra } => {
            input == "Preparing workspace" && !extra.contains_key("deferredWork")
        }
        _ => false,
    }
}

/// Every row at once; the app keeps a [`Timeline`] instead.
#[cfg(test)]
pub fn derive(detail: &ThreadDetail, context: &Context<'_>) -> Vec<Row> {
    let mut timeline = Timeline::default();
    timeline.update(detail, context, None);
    timeline.rows
}

/// The end of the stretch of rows that starts at `start` and shares its run id.
fn segment_end(detail: &ThreadDetail, start: usize) -> usize {
    let run = &detail.rows[start].item.base.run_id;
    detail.rows[start..]
        .iter()
        .position(|row| &row.item.base.run_id != run)
        .map_or(detail.rows.len(), |len| start + len)
}

/// The work of an attempt that a steer replaced.
struct Attempt {
    key: String,
    /// The places in `Turn::kinds` it holds.
    places: Vec<usize>,
}

/// How an item takes part in the timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Prompt,
    /// A message sent into the run while it worked.
    Steer,
    Reply,
    /// Joins a group.
    Work,
    /// A row of its own.
    Alone,
    Pending,
    Plan,
    Subagent,
    Event,
    Interrupted,
}

fn kind_of(item: &TurnItem, detail: &ThreadDetail) -> Option<Kind> {
    Some(match &item.body {
        // The answer to a question shows in the question's row.
        TurnItemBody::UserMessage { message_id, .. } if message_id.starts_with("async-answer:") => {
            return None;
        }
        TurnItemBody::UserMessage { input_intent, .. } => {
            if matches!(input_intent.as_str(), "steer" | "promoted_queued_to_steer") {
                Kind::Steer
            } else {
                Kind::Prompt
            }
        }
        TurnItemBody::AssistantMessage { .. } => Kind::Reply,
        TurnItemBody::ProposedPlan { .. } => Kind::Plan,
        TurnItemBody::ApprovalRequest { request_id, .. } if detail.is_pending(request_id) => {
            Kind::Pending
        }
        TurnItemBody::UserInputRequest { extra, .. } if extra.contains_key("questionAnswer") => {
            Kind::Alone
        }
        _ if is_workspace_preparation(item) => return None,
        _ => match work_log::kind(item) {
            "checkpoint" | "run_interrupt_request" => return None,
            "run_interrupt_result" => Kind::Interrupted,
            "fork" | "handoff" | "compaction" => Kind::Event,
            "subagent" => Kind::Subagent,
            "todo_list" | "system_notice" | "notification" => Kind::Alone,
            "error" if work_log::phase(item) == Phase::Failed => Kind::Alone,
            _ => Kind::Work,
        },
    })
}

/// One run's rows (`range` is a maximal stretch of `detail.rows` with one run id), appended to
/// `out`. Runs derive independently, so an update re-derives only the runs it touched.
fn derive_segment(
    detail: &ThreadDetail,
    context: &Context<'_>,
    range: Range<usize>,
    live_run: Option<&str>,
    out: &mut Vec<Row>,
) {
    let run_id = detail.rows[range.start].item.base.run_id.as_deref();
    let run = run_id.and_then(|id| detail.runs.iter().rev().find(|run| run.id == id));
    let mut start = range.start;
    // An imported thread's turns have no run: each prompt starts its own.
    for end in range.start + 1..=range.end {
        let next = (end < range.end).then(|| kind_of(&detail.rows[end].item, detail));
        if matches!(next, None | Some(Some(Kind::Prompt))) {
            Turn {
                detail,
                context,
                run,
                live: run_id.is_some() && run_id == live_run && end == range.end,
                kinds: (start..end)
                    .filter_map(|ix| Some((ix, kind_of(&detail.rows[ix].item, detail)?)))
                    .collect(),
                end,
            }
            .shown()
            .derive(out);
            start = end;
        }
    }
}

/// A prompt and what came of it.
struct Turn<'a> {
    detail: &'a ThreadDetail,
    context: &'a Context<'a>,
    run: Option<&'a Run>,
    live: bool,
    kinds: Vec<(usize, Kind)>,
    end: usize,
}

struct Fold {
    /// Where its row goes, in `Turn::kinds`.
    at: usize,
    key: String,
    label: String,
    sent: String,
    /// The places in `Turn::kinds` it hides.
    hidden: Vec<usize>,
}

impl Turn<'_> {
    fn item(&self, at: usize) -> &TurnItem {
        &self.detail.rows[at].item
    }

    /// Without what the "Tool calls in chat" setting hides.
    fn shown(mut self) -> Self {
        let calls = self.context.tool_calls;
        if calls == ToolCalls::All {
            return self;
        }
        let zen = calls == ToolCalls::Zen;
        let reply = |&(_, kind): &(usize, Kind)| kind == Kind::Reply;
        let last = self.kinds.iter().rposition(reply).filter(|_| !self.live);
        let last = last.map(|at| self.kinds[at].0);
        let detail = self.detail;
        self.kinds.retain(|&(at, kind)| match kind {
            Kind::Work | Kind::Alone => !calls.hides(&detail.rows[at].item),
            Kind::Reply => !zen || Some(at) == last,
            Kind::Subagent => !zen,
            _ => true,
        });
        self
    }

    fn newest(&self) -> bool {
        self.end == self.detail.rows.len()
    }

    /// In progress in the live run. A thought that something followed is over.
    fn running(&self, at: usize) -> bool {
        self.live
            && work_log::phase(self.item(at)) == Phase::Running
            && !(work_log::is_reasoning(self.item(at)) && at + 1 != self.detail.rows.len())
    }

    fn group(&self, entries: Vec<usize>, first: usize) -> Group {
        let key = format!("group:{}", self.item(first).base.id);
        let open = self.context.expanded.contains(&key);
        let opened = entries
            .iter()
            .copied()
            .filter(|&at| open && self.is_open(at))
            .collect();
        Group {
            key,
            entries,
            open,
            opened,
        }
    }

    fn is_open(&self, at: usize) -> bool {
        // Building the key for every entry of a long thread would cost more than the look-up.
        !self.context.expanded.is_empty()
            && self.context.expanded.contains(&entry_key(self.item(at)))
    }

    fn derive(&self, out: &mut Vec<Row>) {
        let start = out.len();
        let terminal = self.kinds.iter().rposition(|&(at, kind)| {
            kind == Kind::Reply && work_log::text(self.item(at), "delivery") != Some("async")
        });
        let folds = self.folds(terminal);
        let attempts = self.attempts();
        let attempt_of = |place: usize| attempts.iter().find(|of| of.places.contains(&place));
        // The newest work of the live run is one row.
        let tail = if self.live && self.newest() {
            self.kinds
                .iter()
                .rposition(|&(_, kind)| kind != Kind::Work)
                .map_or(0, |at| at + 1)
                .max(
                    attempts
                        .iter()
                        .filter_map(|of| of.places.last())
                        .max()
                        .map_or(0, |last| last + 1),
                )
        } else {
            self.kinds.len()
        };
        let work: Vec<usize> = self.kinds[tail..]
            .iter()
            .map(|&(at, _)| at)
            .filter(|&at| work_log::visible(self.item(at), true))
            .collect();
        let tail = if work.is_empty() {
            self.kinds.len()
        } else {
            tail
        };

        let header = matches!(
            self.kinds.first(),
            Some(&(at, kind)) if kind == Kind::Prompt
                || work_log::kind(self.item(at)) == "notification"
        );
        if self.live && !header {
            out.push(self.working());
        }
        let mut group: Vec<usize> = Vec::new();
        for (place, &(at, kind)) in self.kinds[..tail].iter().enumerate() {
            if let Some(fold) = folds.iter().find(|fold| fold.at == place) {
                self.flush(&mut group, out);
                let of = |at: Option<&usize>| at.map_or(place, |&at| self.kinds[at].0);
                out.push(Row::Fold {
                    key: fold.key.clone(),
                    label: fold.label.clone(),
                    sent: fold.sent.clone(),
                    expanded: self.context.expanded.contains(&fold.key),
                    hides: of(fold.hidden.first())..of(fold.hidden.last()) + 1,
                });
            }
            let is_closed = |fold: &Fold| {
                fold.hidden.contains(&place) && !self.context.expanded.contains(&fold.key)
            };
            if folds.iter().any(is_closed) {
                self.flush(&mut group, out);
                continue;
            }
            let attempt = attempt_of(place);
            if let Some(attempt) = attempt
                && attempt.places.first() == Some(&place)
            {
                self.flush(&mut group, out);
                let of = |place: Option<&usize>| place.map_or(at, |&place| self.kinds[place].0);
                out.push(Row::Attempt {
                    key: attempt.key.clone(),
                    expanded: self.context.expanded.contains(&attempt.key),
                    hides: of(attempt.places.first())..of(attempt.places.last()) + 1,
                });
            }
            if attempt.is_some_and(|of| !self.context.expanded.contains(&of.key)) {
                self.flush(&mut group, out);
                continue;
            }
            self.push(place, at, kind, terminal, &mut group, out);
            if attempt.is_some_and(|of| of.places.last() == Some(&place)) {
                self.flush(&mut group, out);
            }
        }
        self.flush(&mut group, out);
        if self.live {
            self.push_live(&work, start, out);
        } else if let Some(terminal) = terminal {
            self.push_created(terminal, &folds, start, out);
            push_meta(out, start, self.kinds[terminal].0, self.detail);
        }
    }

    /// `attachCreatedThreadSummaries`: the threads the turn started, under its answer. Their own
    /// rows go where they would stand in a closed fold or after the answer.
    fn push_created(&self, terminal: usize, folds: &[Fold], start: usize, out: &mut Vec<Row>) {
        let places = self.kinds.iter().enumerate();
        let created: Vec<(usize, usize)> = places
            .filter(|(_, (at, _))| work_log::kind(self.item(*at)) == "thread_created")
            .map(|(place, &(at, _))| (place, at))
            .collect();
        if created.is_empty() {
            return;
        }
        let closed = |place: usize| {
            folds.iter().any(|fold| {
                let next = folds.iter().map(|of| of.at).find(|&at| at > fold.at);
                !self.context.expanded.contains(&fold.key)
                    && place >= fold.at
                    && next.is_none_or(|next| place < next)
            })
        };
        let goes = |item: usize| {
            created
                .iter()
                .any(|&(place, at)| at == item && (place > terminal || closed(place)))
        };
        let own = out.split_off(start);
        out.extend(own.into_iter().filter(|row| match row {
            Row::Entry { item, .. } => !goes(*item),
            _ => true,
        }));
        let reply = self.kinds[terminal].0;
        if let Some(at) = out.iter().rposition(|row| *row == Row::Assistant(reply)) {
            let rows = created.iter().map(|&(_, at)| Row::Created(at));
            out.splice(at + 1..at + 1, rows);
        }
    }

    /// `failedTimelineRunIds`: the run failed, or met an error it does not say it got over.
    fn failed(&self) -> bool {
        self.run.is_some_and(|run| run.status == RunStatus::Failed)
            || self.kinds.iter().any(|&(at, _)| {
                let item = self.item(at);
                work_log::kind(item) == "error"
                    && work_log::phase(item) == Phase::Failed
                    && item.base.parent_item_id.is_none()
            })
    }

    /// `deriveSupersededAttemptFolds`: what the attempts did that a steer cut off. One that got
    /// as far as an answer stays, and so does everything of a run that failed.
    fn attempts(&self) -> Vec<Attempt> {
        let Some(run) = self.run.filter(|_| !self.failed()) else {
            return Vec::new();
        };
        let superseded = self.detail.attempts.iter().filter(|attempt| {
            attempt["status"] == "superseded" && attempt["runId"].as_str() == Some(run.id.as_str())
        });
        superseded
            .filter_map(|attempt| self.attempt(attempt))
            .collect()
    }

    fn attempt(&self, attempt: &serde_json::Value) -> Option<Attempt> {
        let node = attempt["rootNodeId"].as_str()?;
        let of = |&(_, &(at, _)): &(usize, &(usize, Kind))| {
            self.item(at).base.node_id.as_deref() == Some(node)
        };
        let answers = |at: usize| work_log::text(self.item(at), "phase") == Some("final_answer");
        let mut last = None;
        for (_, &(at, kind)) in self.kinds.iter().enumerate().filter(of) {
            if kind == Kind::Reply && answers(at) {
                return None;
            }
            let output = matches!(kind, Kind::Reply | Kind::Work | Kind::Alone);
            let notice = matches!(
                work_log::kind(self.item(at)),
                "system_notice" | "notification"
            );
            if output && !notice {
                last = Some((at, kind));
            }
        }
        if let Some((at, Kind::Reply)) = last {
            let item = self.item(at);
            let done = item
                .base
                .completed_at
                .as_deref()
                .and_then(time::parse_iso_ms);
            let cut = attempt["completedAt"].as_str().and_then(time::parse_iso_ms);
            if work_log::text(item, "phase").is_none()
                && work_log::phase(item) == Phase::Completed
                && done.zip(cut).is_some_and(|(done, cut)| done < cut)
            {
                return None;
            }
        }
        let working = |place: usize| {
            let row = |(_, kind): &&(usize, Kind)| *kind == Kind::Subagent;
            let runs = |&(at, _): &(usize, Kind)| work_log::phase(self.item(at)) == Phase::Running;
            self.kinds[..place].iter().rev().take_while(row).any(runs)
                || self.kinds[place..].iter().take_while(row).any(runs)
        };
        let hidden = |&(place, &(at, kind)): &(usize, &(usize, Kind))| match kind {
            Kind::Prompt | Kind::Steer | Kind::Pending => false,
            Kind::Subagent => !working(place),
            Kind::Event => work_log::kind(self.item(at)) != "handoff",
            Kind::Reply | Kind::Work | Kind::Alone | Kind::Plan | Kind::Interrupted => !matches!(
                work_log::kind(self.item(at)),
                "system_notice" | "thread_created"
            ),
        };
        let places: Vec<usize> = self
            .kinds
            .iter()
            .enumerate()
            .filter(of)
            .filter(hidden)
            .map(|(place, _)| place)
            .collect();
        (!places.is_empty()).then(|| Attempt {
            key: format!("attempt:{}", attempt["id"].as_str().unwrap_or(node)),
            places,
        })
    }

    /// `viewedImagesRows`, under the work of `entries`.
    fn push_images(&self, entries: &[usize], out: &mut Vec<Row>) {
        let apps = entries.iter().copied();
        out.extend(
            apps.filter(|&at| work_log::app_server(self.item(at)).is_some())
                .map(Row::App),
        );
        let mut seen: Vec<(String, usize, bool)> = Vec::new();
        for &at in entries {
            let item = self.item(at);
            if work_log::phase(item) == Phase::Failed {
                continue;
            }
            let Some(path) = work_log::viewed_image(item) else {
                continue;
            };
            let pending = work_log::phase(item) == Phase::Running;
            match seen.iter_mut().find(|(known, ..)| *known == path) {
                Some((_, _, waits)) => *waits &= pending,
                None => seen.push((path, at, pending)),
            }
        }
        if !seen.is_empty() {
            out.push(Row::Images(
                seen.into_iter()
                    .map(|(_, at, pending)| (at, pending))
                    .collect(),
            ));
        }
    }

    fn working(&self) -> Row {
        Row::Working {
            started_at: self
                .run
                .map(|run| run.started_at.as_ref().unwrap_or(&run.requested_at).clone()),
        }
    }

    fn push(
        &self,
        place: usize,
        at: usize,
        kind: Kind,
        terminal: Option<usize>,
        group: &mut Vec<usize>,
        out: &mut Vec<Row>,
    ) {
        let item = self.item(at);
        if kind == Kind::Work {
            // What outlived the reply, or failed after it, stays apart.
            let apart = !self.live
                && terminal.is_some_and(|terminal| place > terminal)
                && !is_settled_work(item);
            if apart {
                self.flush(group, out);
            }
            group.push(at);
            if apart {
                self.flush(group, out);
            }
            return;
        }
        self.flush(group, out);
        match kind {
            Kind::Prompt | Kind::Steer => out.push(Row::User(at)),
            Kind::Reply => out.push(Row::Assistant(at)),
            Kind::Plan => out.push(Row::Plan {
                item: at,
                open: self.context.expanded.contains(&plan_key(item)),
            }),
            Kind::Pending => out.push(Row::Approval(at)),
            Kind::Event => out.push(Row::Event(at)),
            Kind::Interrupted => out.push(Row::Interrupted(at)),
            Kind::Subagent => match out.last_mut() {
                Some(Row::Subagents { items: with, .. })
                    if with.last().is_some_and(|&last| {
                        self.item(last).base.provider_turn_id == item.base.provider_turn_id
                    }) =>
                {
                    with.push(at);
                }
                _ => out.push(Row::Subagents {
                    items: vec![at],
                    open: self.context.expanded.contains(&subagents_key(item)),
                }),
            },
            Kind::Alone | Kind::Work => out.push(Row::Entry {
                item: at,
                lone: false,
                open: self.is_open(at),
            }),
        }
        if self.live
            && place == 0
            && (kind == Kind::Prompt || work_log::kind(item) == "notification")
        {
            out.push(self.working());
        }
    }

    /// Ends the group: one row for what is visible of it.
    fn flush(&self, group: &mut Vec<usize>, out: &mut Vec<Row>) {
        let all = std::mem::take(group);
        let Some(&first) = all.first() else { return };
        let failed_run = self.failed();
        let entries: Vec<usize> = all
            .into_iter()
            .filter(|&at| work_log::visible(self.item(at), self.live || failed_run))
            .collect();
        if let Some(shown) = entries.iter().copied().rfind(|&at| self.running(at)) {
            out.push(Row::Live {
                group: self.group(entries.clone(), first),
                shown,
                thought: None,
                active: true,
            });
            self.push_images(&entries, out);
            return;
        }
        match entries[..] {
            [] => {}
            [item] if work_log::tool_like(self.item(item)) => {
                out.push(Row::Entry {
                    item,
                    lone: true,
                    open: self.is_open(item),
                });
                self.push_images(&entries, out);
            }
            _ => {
                let items: Vec<&TurnItem> = entries.iter().map(|&at| self.item(at)).collect();
                let summary = match items[..] {
                    [item] => work_log::label(item, ""),
                    _ => work_log::summarize(&items),
                };
                let icon = work_log::summary_icon(&items);
                out.push(Row::Group {
                    group: self.group(entries.clone(), first),
                    summary,
                    icon,
                });
                self.push_images(&entries, out);
            }
        }
    }

    /// The live run's newest work, or that it is thinking.
    fn push_live(&self, work: &[usize], start: usize, out: &mut Vec<Row>) {
        let waits = self
            .detail
            .pending_cards()
            .any(|(request, _)| !request.is_question());
        let mut failed = None;
        if let Some(&latest) = work.last() {
            let running = work.iter().copied().rfind(|&at| self.running(at));
            let item = self.item(latest);
            let went_wrong = work_log::failed(item);
            let group = self.group(work.to_vec(), work[0]);
            if running.is_none() && went_wrong && work_log::phase(item) != Phase::Declined {
                failed = Some(group);
            } else {
                let done = work_log::tool_like(item)
                    && !went_wrong
                    && (work_log::phase(item) == Phase::Completed || work_log::is_reasoning(item));
                out.push(Row::Live {
                    group,
                    shown: running.unwrap_or(latest),
                    thought: work.iter().copied().rfind(|&at| {
                        matches!(&self.item(at).body, TurnItemBody::Reasoning { text, .. }
                            if !text.trim().is_empty())
                    }),
                    active: running.is_some() || (done && !waits),
                });
                self.push_images(work, out);
            }
        }
        if !self.newest() {
            return;
        }
        let writes = self.kinds.last().is_some_and(|&(at, _)| {
            matches!(
                self.item(at).body,
                TurnItemBody::AssistantMessage {
                    streaming: true,
                    ..
                }
            )
        });
        let compacts = self
            .kinds
            .iter()
            .any(|&(at, _)| work_log::kind(self.item(at)) == "compaction" && self.running(at));
        let busy = out[start..]
            .iter()
            .any(|row| matches!(row, Row::Live { active: true, .. }));
        if writes || compacts || (failed.is_none() && (busy || waits)) {
            return;
        }
        let waiting_on = match failed {
            Some(_) => 0,
            None => self.running_subagents(),
        };
        out.push(Row::Thinking {
            label: (waiting_on > 0).then(|| match waiting_on {
                1 => t("Waiting on a subagent").to_owned(),
                n => tr!("Waiting on {count} subagents", count = n),
            }),
            group: failed.clone(),
        });
        if failed.is_some() {
            self.push_images(work, out);
        }
    }

    /// `runningSubagentsAtRunTail`: the children the run has nothing newer than.
    fn running_subagents(&self) -> usize {
        self.kinds
            .iter()
            .rev()
            .take_while(|(_, kind)| matches!(kind, Kind::Reply | Kind::Subagent))
            .filter(|&&(at, kind)| {
                kind == Kind::Subagent && work_log::phase(self.item(at)) == Phase::Running
            })
            .count()
    }

    /// `deriveTurnFolds`: a finished run's work behind "Worked for …", split where the user
    /// wrote into it.
    fn folds(&self, terminal: Option<usize>) -> Vec<Fold> {
        let stopped = self
            .kinds
            .iter()
            .any(|(_, kind)| *kind == Kind::Interrupted);
        let latest = self.run.is_some_and(|run| {
            self.detail
                .runs
                .iter()
                .all(|other| other.ordinal <= run.ordinal)
        });
        let streams = self.kinds.iter().any(|&(at, _)| {
            matches!(
                self.item(at).body,
                TurnItemBody::AssistantMessage {
                    streaming: true,
                    ..
                }
            )
        });
        let zen = self.context.tool_calls == ToolCalls::Zen;
        if zen || self.live || streams || (stopped && latest) {
            return Vec::new();
        }
        let hidden = self.hidden(terminal);
        let compaction =
            |place: usize| work_log::kind(self.item(self.kinds[place].0)) == "compaction";
        if hidden.iter().all(|&place| compaction(place)) {
            return Vec::new();
        }
        let first = usize::from(matches!(self.kinds.first(), Some((_, Kind::Prompt))));
        let mut starts = vec![first];
        for (place, (_, kind)) in self.kinds.iter().enumerate().skip(first) {
            if *kind == Kind::Steer && place > first {
                // Steers in a row split once, after the last of them.
                if starts.last() == Some(&place) && starts.len() > 1 {
                    starts.pop();
                }
                starts.push(place + 1);
            }
        }
        let id = match (self.run, self.kinds.first()) {
            (Some(run), _) => run.id.clone(),
            (None, Some(&(at, _))) => self.item(at).base.id.clone(),
            (None, None) => return Vec::new(),
        };
        let stopped_at = self
            .kinds
            .iter()
            .rfind(|(_, kind)| *kind == Kind::Interrupted)
            .and_then(|&(at, _)| created(self.item(at)));
        starts
            .iter()
            .enumerate()
            .filter_map(|(nth, &from)| {
                let to = starts.get(nth + 1).copied().unwrap_or(self.kinds.len());
                let hidden: Vec<usize> = hidden
                    .iter()
                    .copied()
                    .filter(|place| (from..to).contains(place))
                    .collect();
                if nth > 0 && hidden.iter().all(|&place| compaction(place)) {
                    return None;
                }
                let end_of = |places: Range<usize>| {
                    self.kinds[places]
                        .iter()
                        .filter(|(_, kind)| *kind != Kind::Subagent)
                        .filter_map(|&(at, _)| ended(self.item(at)))
                        .max()
                };
                let (key, label) = if nth == 0 {
                    let times = self.run.filter(|_| latest).and_then(run_times).or_else(|| {
                        let start = created(self.item(self.kinds.first()?.0))?;
                        let end = end_of(from..self.kinds.len())?;
                        Some((start, end.max(stopped_at.unwrap_or(end))))
                    });
                    let stopped = stopped
                        || self
                            .run
                            .is_some_and(|run| latest && run.status == RunStatus::Interrupted);
                    let label = match (stopped, times.map(took)) {
                        (true, Some(took)) => tr!("You stopped after {duration}", duration = took),
                        (true, None) => t("You stopped this response").into(),
                        (false, Some(took)) => tr!("Worked for {duration}", duration = took),
                        (false, None) => t("Worked").into(),
                    };
                    (format!("fold:{id}"), label)
                } else {
                    let steer = self.item(self.kinds[from - 1].0);
                    let times = created(steer).map(|start| {
                        let last = stopped_at.filter(|_| nth + 1 == starts.len());
                        (start, end_of(from..to).max(last).unwrap_or(start))
                    });
                    let label = match times.map(took) {
                        Some(took) => tr!("Continued for {duration}", duration = took),
                        None => t("Continued").into(),
                    };
                    (format!("fold:{id}:steer:{}", steer.base.id), label)
                };
                let first = if nth == 0 { 0 } else { from - 1 };
                let sent = self.kinds.get(first).map(|&(at, _)| self.item(at));
                Some(Fold {
                    at: from,
                    key,
                    label,
                    sent: sent
                        .map_or_else(String::new, |item| work_log::row::when(item).to_owned()),
                    hidden,
                })
            })
            .collect()
    }

    /// The places in `kinds` a fold hides.
    fn hidden(&self, terminal: Option<usize>) -> Vec<usize> {
        let is_compaction = |at: usize| work_log::kind(self.item(at)) == "compaction";
        let last_compaction = self.kinds.iter().rposition(|&(at, _)| is_compaction(at));
        let entries: Vec<Entry<'_>> = self
            .kinds
            .iter()
            .filter_map(|&(at, kind)| self.fold_entry(at, kind))
            .collect();
        let retained = replies::retained(&entries);
        // Subagents started together stay in view while one of them works.
        let working = |place: usize| {
            let row = |(_, kind): &&(usize, Kind)| *kind == Kind::Subagent;
            let runs = |&(at, _): &(usize, Kind)| work_log::phase(self.item(at)) == Phase::Running;
            self.kinds[..place].iter().rev().take_while(row).any(runs)
                || self.kinds[place..].iter().take_while(row).any(runs)
        };
        self.kinds
            .iter()
            .enumerate()
            .filter(|&(place, &(at, kind))| {
                let item = self.item(at);
                let trails = terminal.is_some_and(|terminal| place > terminal);
                match kind {
                    Kind::Reply => Some(place) != terminal && !trails && !retained.contains(&at),
                    Kind::Work => {
                        work_log::kind(item) != "thread_created"
                            && (!trails || is_settled_work(item))
                    }
                    Kind::Alone => {
                        work_log::kind(item) == "todo_list" && (!trails || is_settled_work(item))
                    }
                    Kind::Subagent => !trails && !working(place),
                    Kind::Event => is_compaction(at) && Some(place) != last_compaction,
                    Kind::Prompt | Kind::Steer | Kind::Pending | Kind::Plan | Kind::Interrupted => {
                        false
                    }
                }
            })
            .map(|(place, _)| place)
            .collect()
    }

    fn fold_entry(&self, at: usize, kind: Kind) -> Option<Entry<'_>> {
        let item = self.item(at);
        Some(match kind {
            Kind::Prompt => return None,
            Kind::Steer => Entry::Steer,
            Kind::Reply => {
                let TurnItemBody::AssistantMessage { text, .. } = &item.body else {
                    return None;
                };
                Entry::Reply(Reply {
                    at,
                    text,
                    phase: work_log::text(item, "phase"),
                    mid_run: work_log::text(item, "delivery") == Some("async"),
                })
            }
            Kind::Pending => Entry::Pause,
            _ => match work_log::kind(item) {
                "reasoning" => Entry::Reasoning,
                "user_input_request" if kind == Kind::Alone => Entry::Answer,
                "user_input_request" | "approval_request" | "secret_request" | "link_request"
                | "feedback_request" | "handoff_request" => Entry::Pause,
                "system_notice" => return None,
                _ => Entry::Work {
                    tool: work_log::text(item, "toolName"),
                },
            },
        })
    }
}

/// `workEntryIsFoldableTrailingActivity`.
fn is_settled_work(item: &TurnItem) -> bool {
    work_log::phase(item) != Phase::Running && !work_log::failed(item)
}

/// When an item came, in milliseconds.
fn created(item: &TurnItem) -> Option<i64> {
    let at = item.base.started_at.as_ref();
    time::parse_iso_ms(at.unwrap_or(&item.base.updated_at))
}

/// When it was over: work that was cut short ran until then.
fn ended(item: &TurnItem) -> Option<i64> {
    if matches!(item.body, TurnItemBody::AssistantMessage { .. }) {
        return time::parse_iso_ms(&item.base.updated_at);
    }
    let cut = match work_log::phase(item) {
        Phase::Stopped | Phase::Declined => item.base.completed_at.as_deref(),
        _ => None,
    };
    created(item).max(cut.and_then(time::parse_iso_ms))
}

fn run_times(run: &Run) -> Option<(i64, i64)> {
    Some((
        time::parse_iso_ms(run.started_at.as_deref()?)?,
        time::parse_iso_ms(run.completed_at.as_deref()?)?,
    ))
}

fn took((start, end): (i64, i64)) -> String {
    time::format_duration((end - start).max(0) as f64 / 1000.)
}

/// `attachTrailingToolGroupsToAssistant`: a run's last reply that work follows gets its footer
/// after that work.
fn push_meta(out: &mut Vec<Row>, start: usize, reply: usize, detail: &ThreadDetail) {
    let Some(at) = out[start..]
        .iter()
        .rposition(|row| *row == Row::Assistant(reply))
    else {
        return;
    };
    let after = start + at + 1;
    let trails = |row: &Row| match row {
        Row::Group { .. } | Row::Interrupted(_) | Row::Created(_) => true,
        Row::Images(_) | Row::App(_) => false,
        Row::Entry { item, .. } => {
            let item = &detail.rows[*item].item;
            work_log::tool_like(item) || (work_log::kind(item) == "error" && work_log::failed(item))
        }
        _ => false,
    };
    if let Some(last) = out[after..].iter().rposition(trails) {
        out.insert(after + last + 1, Row::Meta(reply));
    }
}

/// The derived rows, kept so an update re-derives only from the run it touched and splices just
/// the rows whose look changed.
#[derive(Debug, Default)]
pub struct Timeline {
    pub rows: Vec<Row>,
    /// A hash of each row and the versions of the items it shows (see [`signature`]).
    signatures: Vec<u64>,
    /// `(detail row, timeline row)` where each run's rows start.
    starts: Vec<(usize, usize)>,
}

impl Timeline {
    /// Re-derives from the run holding detail row `from - 1` (everything when `None`), and returns
    /// the list splice: rows `old` (before) became `new_len` rows.
    pub fn update(
        &mut self,
        detail: &ThreadDetail,
        context: &Context<'_>,
        from: Option<usize>,
    ) -> Option<(Range<usize>, usize)> {
        // Rows before `from` are unchanged, so every run that starts before the one holding
        // `from - 1` derives the same rows; a row at `from` may join that run.
        let keep = match from {
            Some(from) if from > 0 => self
                .starts
                .iter()
                .rposition(|&(start, _)| start < from)
                .unwrap_or(0),
            _ => 0,
        };
        let (detail_start, row_start) = self.starts.get(keep).copied().unwrap_or((0, 0));
        self.starts.truncate(keep);
        self.rows.truncate(row_start);
        let old = self
            .signatures
            .split_off(row_start.min(self.signatures.len()));

        let live_run = detail.activity_run().map(|run| run.id.as_str());
        let mut start = detail_start.min(detail.rows.len());
        while start < detail.rows.len() {
            let end = segment_end(detail, start);
            self.starts.push((start, self.rows.len()));
            derive_segment(detail, context, start..end, live_run, &mut self.rows);
            start = end;
        }
        // A run that has nothing of its own yet.
        if let Some(run) = detail.activity_run()
            && detail
                .rows
                .last()
                .is_some_and(|row| row.item.base.run_id.as_deref() != Some(run.id.as_str()))
        {
            self.rows.push(Row::Working {
                started_at: Some(run.started_at.as_ref().unwrap_or(&run.requested_at).clone()),
            });
            if detail.pending_cards().next().is_none() {
                self.rows.push(Row::Thinking {
                    label: None,
                    group: None,
                });
            }
        }
        self.signatures.extend(
            self.rows[row_start..]
                .iter()
                .map(|row| signature(row, detail)),
        );
        diff(&old, &self.signatures[row_start..])
            .map(|(range, new_len)| (range.start + row_start..range.end + row_start, new_len))
    }

    /// The closed fold that hides a detail row.
    pub fn fold_over(&self, item: usize) -> Option<&str> {
        self.rows.iter().find_map(|row| match row {
            Row::Fold {
                key,
                hides,
                expanded: false,
                ..
            }
            | Row::Attempt {
                key,
                hides,
                expanded: false,
            } if hides.contains(&item) => Some(key.as_str()),
            _ => None,
        })
    }
}

/// `formatWorkspaceRelativePath`: under the root, `{rootFolder}/{relative}`.
pub fn display_path(path: &str, root: &str) -> String {
    let root = root.trim_end_matches('/');
    let folder = root.rsplit('/').next().unwrap_or(root);
    if let Some(relative) = path
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        format!("{folder}/{relative}")
    } else if !path.starts_with('/') && !folder.is_empty() {
        format!("{folder}/{path}")
    } else {
        path.to_owned()
    }
}

/// Whether a row's item belongs to the live run.
pub fn is_live(item: &TurnItem, detail: &ThreadDetail) -> bool {
    detail
        .activity_run()
        .is_some_and(|run| item.base.run_id.as_deref() == Some(run.id.as_str()))
}

/// A row's identity plus what changes its look (its items' versions and pending state).
fn signature(row: &Row, detail: &ThreadDetail) -> u64 {
    let mut hasher = DefaultHasher::new();
    row.hash(&mut hasher);
    let mut item = |ix: usize| {
        let item = &detail.rows[ix].item;
        detail.item_version(&item.base.id).hash(&mut hasher);
        item_request_id(item)
            .is_some_and(|id| detail.is_pending(id))
            .hash(&mut hasher);
    };
    match row {
        Row::User(ix)
        | Row::Assistant(ix)
        | Row::Entry { item: ix, .. }
        | Row::Plan { item: ix, .. }
        | Row::Event(ix)
        | Row::Approval(ix)
        | Row::Interrupted(ix)
        | Row::Created(ix)
        | Row::App(ix)
        | Row::Meta(ix) => item(*ix),
        Row::Group { group, .. }
        | Row::Live { group, .. }
        | Row::Thinking {
            group: Some(group), ..
        } => group.entries.iter().for_each(|ix| item(*ix)),
        Row::Subagents { items, .. } => items.iter().for_each(|ix| item(*ix)),
        Row::Images(images) => images.iter().for_each(|(ix, _)| item(*ix)),
        Row::Working { .. }
        | Row::Fold { .. }
        | Row::Attempt { .. }
        | Row::Thinking { group: None, .. } => {}
    }
    hasher.finish()
}

/// The smallest splice that turns `old` into `new`.
pub fn diff<T: PartialEq>(old: &[T], new: &[T]) -> Option<(Range<usize>, usize)> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Some((prefix..old.len() - suffix, new.len() - suffix - prefix))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use t3_client::store::RowsChange;
    use t3_client::t3_protocol::thread::ThreadStreamItem;

    /// The first thread snapshot in a captured fixture (`t3-protocol/tests/fixtures`).
    fn fixture_detail(name: &str) -> ThreadDetail {
        let path = format!(
            "{}/../t3-protocol/tests/fixtures/{name}.ndjson",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(path).expect("fixture");
        for line in text.lines() {
            let record: Value = serde_json::from_str(line).expect("record");
            let Ok(frame) = serde_json::from_str::<Value>(record["frame"].as_str().unwrap_or(""))
            else {
                continue;
            };
            for value in frame["values"].as_array().into_iter().flatten() {
                if value["kind"] == "snapshot" && value.get("projection").is_some() {
                    let item: ThreadStreamItem =
                        serde_json::from_value(value.clone()).expect("snapshot");
                    if let ThreadStreamItem::Snapshot(snapshot) = item {
                        return ThreadDetail::from_snapshot(*snapshot);
                    }
                }
            }
        }
        panic!("no thread snapshot in {name}")
    }

    #[test]
    fn a_finished_run_folds_behind_its_duration() {
        let detail = fixture_detail("turn-dispatch-decline");
        let expanded = HashSet::new();
        let rows = derive(
            &detail,
            &Context {
                expanded: &expanded,
                tool_calls: ToolCalls::All,
            },
        );
        assert!(matches!(rows[0], Row::User(_)));
        let Row::Fold {
            label, expanded, ..
        } = &rows[1]
        else {
            panic!("fold after the prompt: {rows:?}")
        };
        assert!(label.starts_with("Worked for "), "{label}");
        assert!(!expanded);
        // Only the run's last reply stays out of the fold.
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(matches!(rows[2], Row::Assistant(_)));

        let open: HashSet<String> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Fold { key, .. } => Some(key.clone()),
                _ => None,
            })
            .collect();
        let unfolded = derive(
            &detail,
            &Context {
                expanded: &open,
                tool_calls: ToolCalls::All,
            },
        );
        assert!(unfolded.len() > rows.len());
        assert!(
            unfolded
                .iter()
                .any(|row| matches!(row, Row::Group { .. } | Row::Entry { .. }))
        );
    }

    #[test]
    fn paths_are_shown_from_the_workspace_folder() {
        assert_eq!(
            display_path("/tmp/m5-scratch/package.json", "/tmp/m5-scratch"),
            "m5-scratch/package.json"
        );
        assert_eq!(
            display_path("src/a.ts", "/tmp/m5-scratch/"),
            "m5-scratch/src/a.ts"
        );
        assert_eq!(display_path("/etc/hosts", "/tmp/m5-scratch"), "/etc/hosts");
    }

    /// `runs` copies of the fixture's finished run, the last one still streaming its reply.
    fn long_thread(runs: u64) -> ThreadDetail {
        let template = fixture_detail("turn-dispatch-decline");
        let mut detail = template.clone();
        detail.runs.clear();
        detail.items.clear();
        detail.rows.clear();
        for run_ix in 1..=runs {
            let mut run = serde_json::to_value(&template.runs[0]).unwrap();
            let run_id = format!("run:synthetic:{run_ix}");
            run["id"] = run_id.clone().into();
            run["ordinal"] = run_ix.into();
            let last = run_ix == runs;
            if last {
                run["status"] = "running".into();
                run["completedAt"] = Value::Null;
            }
            detail.runs.push(serde_json::from_value(run).unwrap());
            let count = template.rows.len();
            for (k, row) in template.rows.iter().enumerate() {
                let mut item = serde_json::to_value(&row.item).unwrap();
                let id = format!("{}#{run_ix}", row.item.base.id);
                item["id"] = id.clone().into();
                item["runId"] = run_id.clone().into();
                item["ordinal"] = (run_ix * 1_000_000 + k as u64).into();
                if last && k == count - 1 {
                    item["type"] = "assistant_message".into();
                    item["messageId"] = format!("message#{run_ix}").into();
                    item["text"] = "".into();
                    item["streaming"] = true.into();
                    item["status"] = "running".into();
                }
                let item: TurnItem = serde_json::from_value(item).unwrap();
                detail.items.push(item.clone());
                detail
                    .rows
                    .push(t3_client::t3_protocol::thread::ProjectedTurnItem {
                        position: detail.rows.len() as u64,
                        visibility: "local".into(),
                        source_thread_id: item.base.thread_id.clone(),
                        source_item_id: id,
                        item,
                    });
            }
        }
        detail
    }

    /// A text delta on the streaming reply (the last row), as the server sends it.
    fn delta(detail: &ThreadDetail, offset: u64, chunk: &str) -> ThreadStreamItem {
        let last = &detail.rows.last().unwrap().item;
        ThreadStreamItem::TextDelta(t3_client::t3_protocol::thread::TextDelta {
            sequence: detail.cursor + 1,
            target: t3_client::t3_protocol::thread::TextDeltaTarget::TurnItem,
            id: last.base.id.clone(),
            offset,
            chunk: chunk.into(),
            occurred_at: last.base.updated_at.clone(),
            mirror_item_id: None,
            updated_at: None,
            mirror_updated_at: None,
            done: None,
        })
    }

    /// Streaming cost over a long thread: store apply plus the timeline update, per delta. It
    /// should not grow with the thread.
    /// `cargo test -p t3-desktop --bin t3-desktop streaming_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "timing measurement, run by hand"]
    fn streaming_cost_on_a_long_thread() {
        use std::time::{Duration, Instant};

        let expanded = HashSet::new();
        let context = Context {
            expanded: &expanded,
            tool_calls: ToolCalls::All,
        };
        for runs in [200, 2000] {
            let mut detail = long_thread(runs);
            let mut timeline = Timeline::default();
            timeline.update(&detail, &context, None);
            let chunk = "streamed words, ";
            let (mut store_time, mut timeline_time) = (Duration::ZERO, Duration::ZERO);
            for n in 0..200u64 {
                let delta = delta(&detail, n * chunk.len() as u64, chunk);
                let started = Instant::now();
                let change = detail.apply(delta).unwrap();
                let applied = Instant::now();
                let RowsChange::Splice { old, .. } = change.rows else {
                    panic!("a delta splices its row")
                };
                let splice = timeline.update(&detail, &context, Some(old.start));
                assert_eq!(
                    splice.map(|(old, new_len)| (old.len(), new_len)),
                    Some((1, 1))
                );
                store_time += applied - started;
                timeline_time += applied.elapsed();
            }
            let per = |total: Duration| total.as_secs_f64() * 1e6 / 200.;
            println!(
                "{} items, {} timeline rows: per delta store {:.1} µs, timeline {:.1} µs",
                detail.rows.len(),
                timeline.rows.len(),
                per(store_time),
                per(timeline_time),
            );
            assert_eq!(timeline.rows, derive(&detail, &context));
        }
    }

    #[test]
    fn an_update_re_derives_only_the_live_run() {
        let expanded = HashSet::new();
        let context = Context {
            expanded: &expanded,
            tool_calls: ToolCalls::All,
        };
        let mut detail = long_thread(4);
        let mut timeline = Timeline::default();
        timeline.update(&detail, &context, None);
        assert_eq!(timeline.rows, derive(&detail, &context));
        let before = timeline.rows.clone();

        // A streamed token redraws one row.
        let change = detail.apply(delta(&detail, 0, "Hi")).unwrap();
        let RowsChange::Splice { old, .. } = change.rows else {
            panic!("a delta splices its row")
        };
        let (range, new_len) = timeline
            .update(&detail, &context, Some(old.start))
            .expect("the streamed row changed");
        assert_eq!((range.len(), new_len), (1, 1));
        assert_eq!(timeline.rows, before, "same rows, one redrawn");

        // A new work item in the live run lands where a full derivation puts it.
        let mut item = serde_json::to_value(&detail.rows[3].item).unwrap();
        item["id"] = "turn-item:new-command".into();
        item["ordinal"] = (detail.rows.last().unwrap().item.base.ordinal + 1).into();
        let event: ThreadStreamItem = serde_json::from_value(serde_json::json!({
            "kind": "event",
            "sequence": detail.cursor + 1,
            "event": {
                "id": "event:new-command",
                "threadId": detail.thread.id,
                "occurredAt": "2026-12-12T13:00:00.000Z",
                "type": "turn-item.updated",
                "payload": item,
            },
        }))
        .unwrap();
        let change = detail.apply(event).unwrap();
        let RowsChange::Splice { old, .. } = change.rows else {
            panic!("a new item splices")
        };
        assert!(
            timeline
                .update(&detail, &context, Some(old.start))
                .is_some()
        );
        assert_eq!(timeline.rows, derive(&detail, &context));
    }

    #[test]
    fn diff_finds_the_changed_middle() {
        let old = vec![0u64, 1, 2];
        let mut new = old.clone();
        new[1] = 7;
        assert_eq!(diff(&old, &new), Some((1..2, 1)));
        new.push(3);
        assert_eq!(diff(&old, &new), Some((1..3, 3)));
        assert_eq!(diff(&old, &old), None);
    }
}
