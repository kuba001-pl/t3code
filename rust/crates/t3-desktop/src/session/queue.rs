//! The messages that wait for their turn, and whether a message can join the running one
//! (`threadWorkflows.ts`, `composerDispatch.ts`).

use gpui_kit::{App, Context, SharedString};
use serde_json::{Value, json};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::commands::{DeliveryIntent, DispatchMode, MessageDispatch};
use t3_client::t3_protocol::common::{
    InteractionMode, ModelSelection, RunStatus, RuntimeMode, ThreadId, new_id,
};
use t3_client::t3_protocol::thread::{
    ConversationMessage, ItemStatus, Run, RuntimeRequestStatus, TurnItemBody,
};

use super::{Outgoing, Selection, Session};
use crate::composer::Intent;
use crate::i18n::t;

/// How a message reaches a thread that may be at work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Delivery {
    /// Nothing runs: the message starts the turn.
    #[default]
    Auto,
    Queue,
    Steer,
}

impl Delivery {
    pub(super) fn mark(self, dispatch: &mut MessageDispatch, fresh: bool) {
        match self {
            Self::Auto => {}
            // A fresh session starts its own turn.
            Self::Steer if !fresh => dispatch.delivery_intent = Some(DeliveryIntent::Steer),
            Self::Queue | Self::Steer => {
                dispatch.dispatch_mode = DispatchMode::QueueAfterActive;
                dispatch.delivery_intent = None;
            }
        }
    }
}

/// `isSlashCommand`: the message only invokes a command.
pub fn is_command(text: &str, attached: bool) -> bool {
    let Some(rest) = text.trim().strip_prefix('/').filter(|_| !attached) else {
        return false;
    };
    let name = rest.split(char::is_whitespace).next().unwrap_or_default();
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-'))
}

fn is_goal_command(text: &str) -> bool {
    text.split_whitespace().next() == Some("/goal")
}

pub struct Queued<'a> {
    pub run: &'a Run,
    pub message: Option<&'a ConversationMessage>,
    /// After Stop the server still moves a queued command first, but rejects a steer.
    stop_blocks: bool,
    /// A fresh session or a requested result needs its own turn.
    own_turn: bool,
}

impl Queued<'_> {
    pub fn guest(&self) -> Option<&Value> {
        let context = self.message?.extra.get("context")?;
        context.get("guest").filter(|guest| guest.is_object())
    }

    /// A guest's message shows the guest's words; the agent gets them with the name.
    pub fn text(&self) -> &str {
        let guest = self.guest().and_then(|guest| guest["text"].as_str());
        guest
            .or_else(|| self.message.map(|message| message.text.as_str()))
            .unwrap_or(t("Queued message"))
    }

    pub fn moves_first(&self) -> bool {
        self.message.is_some_and(|message| {
            is_command(&message.text, !message.attachments.is_empty())
                && !is_goal_command(&message.text)
        })
    }
}

/// `ThreadQueueWorkflowState`.
pub struct Queue<'a> {
    pub runs: Vec<Queued<'a>>,
    active: Option<&'a Run>,
    /// The turn is a compaction, which a promoted message stops instead of steering.
    pub skips_compaction: bool,
    /// Nothing runs: a message can start its turn right away.
    pub idle: bool,
    can_promote: bool,
}

impl<'a> Queue<'a> {
    pub fn of(detail: &'a ThreadDetail) -> Self {
        let active = active_run(detail);
        let session = provider_session(detail);
        let skips_compaction = active
            .and_then(|run| message(detail, &run.user_message_id))
            .is_some_and(is_compaction);
        let turns = session.map(|session| &session["capabilities"]["turns"]);
        let steers = turns.is_some_and(supports_steering);
        let steerable = active.is_some_and(|run| {
            run.status == RunStatus::Running
                && run
                    .extra
                    .get("activeAttemptId")
                    .and_then(Value::as_str)
                    .is_some_and(|attempt| {
                        detail.provider_turns.iter().any(|turn| {
                            turn["runAttemptId"] == attempt && turn["status"] == "running"
                        })
                    })
        });
        let starting = active
            .is_some_and(|run| matches!(run.status, RunStatus::Preparing | RunStatus::Starting));
        let stopped =
            !skips_compaction && active.is_some_and(|run| stop_requested(detail, &run.id));
        let mut runs: Vec<_> = user_queued(detail)
            .map(|(run, message)| Queued {
                run,
                message,
                stop_blocks: stopped
                    && !message.is_some_and(|message| {
                        is_command(&message.text, !message.attachments.is_empty())
                    }),
                own_turn: run.extra.get("freshContext") == Some(&Value::Bool(true))
                    || run
                        .extra
                        .get("outputSchema")
                        .is_some_and(|schema| !schema.is_null()),
            })
            .collect();
        runs.sort_by_key(|queued| {
            let ordinal = queued.run.ordinal;
            let position = queued
                .run
                .extra
                .get("queuePosition")
                .and_then(Value::as_f64);
            ((position.unwrap_or(ordinal as f64) * 1000.) as i64, ordinal)
        });
        Self {
            runs,
            active,
            skips_compaction,
            idle: active.is_none()
                && ["archivedAt", "deletedAt"]
                    .iter()
                    .all(|at| detail.thread.extra.get(*at).is_none_or(Value::is_null)),
            can_promote: skips_compaction
                || starting && (turns.is_none() || steers)
                || steerable && steers,
        }
    }

    pub fn can_send(&self, queued: &Queued) -> bool {
        self.idle
            || self.can_promote
                && !queued.stop_blocks
                && (!queued.own_turn || self.skips_compaction)
    }

    /// `queuedRunMoves`: the runs a move up and a move down go before. `Some(None)` is the end.
    pub fn moves(&self, index: usize) -> [Option<Option<String>>; 2] {
        let id = |at: usize| self.runs.get(at).map(|queued| queued.run.id.clone());
        [
            index.checked_sub(1).and_then(id).map(Some),
            id(index + 1).map(|_| id(index + 2)),
        ]
    }
}

fn message<'a>(detail: &'a ThreadDetail, id: &str) -> Option<&'a ConversationMessage> {
    detail.messages.iter().find(|message| message.id == id)
}

/// `isCompactionCommandMessage`.
fn is_compaction(message: &ConversationMessage) -> bool {
    message.attachments.is_empty() && message.text.trim().eq_ignore_ascii_case("/compact")
}

/// `resolveActiveThreadRun`.
fn active_run(detail: &ThreadDetail) -> Option<&Run> {
    let mut runs = detail.runs.iter();
    runs.rfind(|run| run.status != RunStatus::Queued && run.status.is_active())
}

/// `getUserQueuedThreadRuns`: without the wake-ups T3 Code queues for finished work.
fn user_queued(
    detail: &ThreadDetail,
) -> impl Iterator<Item = (&Run, Option<&ConversationMessage>)> {
    let queued = detail
        .runs
        .iter()
        .filter(|run| run.status == RunStatus::Queued);
    queued
        .map(|run| (run, message(detail, &run.user_message_id)))
        .filter(|(_, message)| {
            !message.is_some_and(|message| {
                ["delegatedCompletion", "notification"]
                    .iter()
                    .any(|name| message.extra.contains_key(*name))
            })
        })
}

pub fn queued_count(detail: &ThreadDetail) -> usize {
    user_queued(detail).count()
}

/// `resolveThreadProviderSession`.
fn provider_session(detail: &ThreadDetail) -> Option<&Value> {
    let of_run = active_run(detail).and_then(|run| run.extra.get("providerThreadId")?.as_str());
    let id = of_run.or(detail.thread.active_provider_thread_id.as_deref());
    let mut threads = detail.provider_threads.iter();
    let attached = id
        .and_then(|id| threads.find(|thread| thread["id"] == id))
        .or_else(|| {
            let mut threads = detail.provider_threads.iter();
            threads.find(|thread| {
                thread["appThreadId"] == detail.thread.id.as_str()
                    && !thread["providerSessionId"].is_null()
            })
        });
    let sessions = &detail.provider_sessions;
    match attached.and_then(|thread| thread["providerSessionId"].as_str()) {
        Some(id) => sessions.iter().find(|session| session["id"] == id),
        None => sessions
            .iter()
            .rfind(|session| session["status"] != "stopped" && session["status"] != "error"),
    }
}

impl Session {
    /// `getStartedThreadModelChangeBlockReason`: the open thread cannot move to `provider`.
    pub fn keeps_provider(&self, provider: &str, cx: &App) -> bool {
        let Selection::Thread(_) = self.selection else {
            return false;
        };
        let detail = &self.thread.read(cx).detail;
        let Some(session) = detail.as_ref().and_then(provider_session) else {
            return false;
        };
        session["providerInstanceId"] != provider
            && session["capabilities"]["sessions"]["supportsProviderSwitchingViaHandoff"] != true
    }
}

fn supports_steering(turns: &Value) -> bool {
    turns["supportsActiveSteering"] == true
        || turns["supportsInterrupt"] == true && turns["supportsSteeringByInterruptRestart"] == true
}

/// `runStopRequested`: the server rejects a steer into a run that Stop has reached.
fn stop_requested(detail: &ThreadDetail, run: &str) -> bool {
    detail.items.iter().any(|item| {
        item.base.run_id.as_deref() == Some(run)
            && item.body.type_name() == "run_interrupt_request"
            && item.base.status != ItemStatus::Cancelled
    })
}

/// `threadCanSteer`: whether the running turn takes another message.
pub fn can_steer(detail: &ThreadDetail) -> bool {
    let turns = provider_session(detail).map(|session| &session["capabilities"]["turns"]);
    if turns.is_some_and(|turns| !supports_steering(turns)) {
        return false;
    }
    let Some(run) = active_run(detail) else {
        return true;
    };
    if stop_requested(detail, &run.id) {
        return false;
    }
    let compaction = |wanted: fn(ItemStatus) -> bool| {
        detail.items.iter().any(|item| {
            item.base.run_id.as_ref() == Some(&run.id)
                && item.body.type_name() == "compaction"
                && wanted(item.base.status)
        })
    };
    let ended = |status| {
        matches!(
            status,
            ItemStatus::Completed
                | ItemStatus::Failed
                | ItemStatus::Interrupted
                | ItemStatus::Cancelled
        )
    };
    let commanded = message(detail, &run.user_message_id).is_some_and(is_compaction);
    if commanded && !compaction(ended) {
        return false;
    }
    let takes_steers = turns.is_some_and(|turns| turns["activeSteeringDuringCompaction"] == true);
    !compaction(|status| status == ItemStatus::Running) || takes_steers && !commanded
}

/// What the Resume button starts again (`deriveResumableRunId`, `canResumeThread`).
struct Resume {
    /// The turn to continue; without one only the held queue is released.
    run: Option<String>,
    held: bool,
}

fn resumable(detail: &ThreadDetail) -> Option<Resume> {
    let held = detail.runs.iter().any(|run| {
        run.status == RunStatus::Queued && run.extra.get("queueHeld") == Some(&Value::Bool(true))
    });
    let run = resumable_run(detail).map(|run| run.id.clone());
    let pending = || {
        let mut requests = detail.runtime_requests.iter();
        requests.any(|request| request.status == RuntimeRequestStatus::Pending)
    };
    match run {
        None => held.then_some(Resume { run: None, held }),
        run => (!pending()).then_some(Resume { run, held }),
    }
}

fn resumable_run(detail: &ThreadDetail) -> Option<&Run> {
    let executed = detail.runs.iter().filter(|run| {
        run.status != RunStatus::Queued
            && !(run.status == RunStatus::Cancelled && run.started_at.is_none())
    });
    // `runRanAfter`: a turn without an end is the last one.
    let run = executed.max_by_key(|run| {
        let end = run.completed_at.as_deref().map(crate::time::parse_iso_ms);
        (end.flatten().unwrap_or(i64::MAX), run.ordinal)
    })?;
    let limited = || {
        let failures = detail.items.iter().filter(|item| {
            item.body.type_name() == "error"
                && item.base.status == ItemStatus::Failed
                && item.base.run_id.as_ref() == Some(&run.id)
                && item.base.node_id.as_deref()
                    == run.extra.get("rootNodeId").and_then(Value::as_str)
        });
        failures
            .max_by_key(|item| {
                (
                    crate::time::parse_iso_ms(&item.base.updated_at),
                    item.base.ordinal,
                )
            })
            .and_then(|item| crate::work_log::fields(item).get("failure"))
            .is_some_and(|failure| failure["class"] == "usage_limit")
    };
    let stopped =
        run.status == RunStatus::Interrupted || run.status == RunStatus::Failed && limited();
    // Without native resume the server can only resend a message the provider never received.
    let resumes = || {
        run_session(detail, run)
            .is_none_or(|session| session["capabilities"]["turns"]["supportsNativeResume"] != false)
    };
    (stopped && (resumes() || is_unsent(detail, run))).then_some(run)
}

/// `runProviderSession`.
fn run_session<'a>(detail: &'a ThreadDetail, run: &Run) -> Option<&'a Value> {
    let thread = run.extra.get("providerThreadId").and_then(|id| {
        let mut threads = detail.provider_threads.iter();
        threads.find(|thread| thread["id"] == *id)
    });
    let mut sessions = detail.provider_sessions.iter();
    match thread.map(|thread| &thread["providerSessionId"]) {
        Some(id) if !id.is_null() => sessions.find(|session| session["id"] == *id),
        _ => sessions
            .rfind(|session| session["providerInstanceId"] == run.provider_instance_id.as_str()),
    }
}

/// Whether `unsentManualContinuationSource` finds a message for a continuation of `run`.
fn is_unsent(detail: &ThreadDetail, run: &Run) -> bool {
    let mut source = run;
    let mut visited = Vec::new();
    loop {
        if visited.contains(&source.id.as_str()) {
            return false;
        }
        visited.push(&source.id);
        let latest = |wanted: &dyn Fn(&Value) -> bool| {
            let attempts = detail.attempts.iter();
            let own = attempts
                .filter(|attempt| attempt["runId"] == source.id.as_str() && wanted(attempt));
            own.filter_map(|attempt| attempt["attemptOrdinal"].as_u64())
                .max()
                .unwrap_or(0)
        };
        let accepted = latest(&|attempt| {
            detail
                .provider_turns
                .iter()
                .any(|turn| turn["runAttemptId"] == attempt["id"] && turn["promptDropped"] != true)
        });
        if latest(&|attempt| attempt["reason"] == "steering_restart") > accepted {
            return true;
        }
        if accepted > 0 {
            return false;
        }
        let Some(earlier) = source.extra.get("manualContinuationOfRunId") else {
            return true;
        };
        let Some(earlier) = detail.runs.iter().find(|run| *earlier == run.id.as_str()) else {
            return false;
        };
        source = earlier;
    }
}

/// A Stop the provider has not finished yet (`presentRunStop`).
pub struct RunStop {
    pub run: String,
    /// The provider did not confirm it in time, so Force stop is offered.
    pub unresponsive: bool,
    pub requested_at: Option<i64>,
    /// The run already ended; the Stop was for its background work.
    pub background: bool,
}

pub fn run_stop(detail: &ThreadDetail) -> Option<RunStop> {
    let newest = |wanted: fn(RunStatus) -> bool| {
        let runs = detail.runs.iter().filter(|run| wanted(run.status));
        runs.max_by_key(|run| run.ordinal)
    };
    let active = newest(|status| {
        matches!(
            status,
            RunStatus::Preparing | RunStatus::Starting | RunStatus::Running
        )
    });
    let run = active.or_else(|| newest(|status| status != RunStatus::Queued))?;
    let mut request = None;
    for item in &detail.items {
        if item.base.run_id.as_ref() != Some(&run.id) || item.base.status == ItemStatus::Cancelled {
            continue;
        }
        match item.body.type_name() {
            "run_interrupt_result" => return None,
            "run_interrupt_request" => request = Some(item),
            _ => {}
        }
    }
    let request = request?;
    let unresponsive = match &request.body {
        TurnItemBody::Other(fields) => fields.get("unresponsiveAt").is_some_and(|at| !at.is_null()),
        _ => false,
    };
    if active.is_none() && !unresponsive {
        return None;
    }
    let at = (request.base.started_at.as_ref()).unwrap_or(&request.base.updated_at);
    Some(RunStop {
        run: run.id.clone(),
        unresponsive,
        requested_at: crate::time::parse_iso_ms(at),
        background: active.is_none(),
    })
}

type Settled = Box<dyn FnOnce(&mut Session, Option<String>, &mut Context<Session>)>;

impl Session {
    /// `resolveComposerDispatchMode`: what Enter does with a message now, or with `other` the
    /// opposite of it.
    pub fn delivery(&self, other: bool, cx: &App) -> Delivery {
        let model = self.thread.read(cx);
        let Some(detail) = model
            .detail
            .as_ref()
            .filter(|detail| detail.activity_run().is_some())
        else {
            return Delivery::Auto;
        };
        if !can_steer(detail) {
            return Delivery::Queue;
        }
        if self.queues_follow_ups(cx) == other {
            Delivery::Steer
        } else {
            Delivery::Queue
        }
    }

    /// The "Follow-up behavior" setting. An answer to an open approval always steers.
    pub fn queues_follow_ups(&self, cx: &App) -> bool {
        let approval = self.thread.read(cx).detail.as_ref().is_some_and(|detail| {
            let mut cards = detail.pending_cards();
            cards.any(|(request, _)| !request.is_question())
        });
        !approval && crate::settings::store::client_read("followUpBehavior", cx) == "queue"
    }

    /// "Send now": starts the turn when nothing runs, else hands the message to the running one.
    pub fn send_queued(
        &mut self,
        run: &str,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Context<Self>) + 'static,
    ) {
        let command = self.thread.read(cx).detail.as_ref().and_then(|detail| {
            let queue = Queue::of(detail);
            let (kind, fields) = if queue.idle {
                ("queued-run.start", json!({ "runId": run }))
            } else {
                let fields = json!({ "queuedRunId": run, "targetRunId": queue.active?.id });
                ("queued-message.promote-to-steer", fields)
            };
            Some((detail.thread.id.clone(), kind, fields))
        });
        let Some((thread, kind, fields)) = command else {
            return done(cx);
        };
        let failure = Some(t("Could not send queued message"));
        self.queue_command(kind, &thread, fields, failure, cx, done);
    }

    /// Whether the open thread has something to resume, and whether that is on its way already.
    pub fn resume_state(&self, cx: &App) -> Option<bool> {
        let detail = self.thread.read(cx).detail.as_ref()?;
        resumable(detail).filter(|_| self.missing_folder().is_none())?;
        Some(self.resuming.contains(&detail.thread.id))
    }

    /// The Resume button (`useComposerResume`): continues the stopped turn in the composer's
    /// model and mode, then releases the held queue.
    pub fn resume(&mut self, model: Option<ModelSelection>, cx: &mut Context<Self>) {
        let detail = self.thread.read(cx).detail.as_ref();
        let Some((thread, resume)) =
            detail.and_then(|detail| Some((detail.thread.id.clone(), resumable(detail)?)))
        else {
            return;
        };
        if !self.can_send() || !self.resuming.insert(thread.clone()) {
            return;
        }
        self.forgive(&thread, cx);
        cx.notify();
        let Some(run) = resume.run else {
            return self.release_queue(&thread, cx);
        };
        let instance = model.as_ref().map(|model| model.instance_id.as_str());
        let mode = self.compatible_runtime_mode(instance, cx).1;
        let mut turn = json!({
            "createdBy": "user",
            "creationSource": "web",
            "messageId": new_id(),
            "manualContinuationOfRunId": run,
            // Servers without native resume send this text as it is.
            "text": "Continue where you left off.",
            "attachments": [],
            "dispatchMode": {"type": "start_immediately"},
        });
        if let Some(model) = model {
            turn["modelSelection"] = json!(model);
        }
        let held = resume.held;
        let id = thread.clone();
        let start = move |this: &mut Self, cx: &mut Context<Self>| {
            this.thread_command(
                "message.dispatch",
                &id.clone(),
                turn,
                cx,
                move |this, error, cx| match error {
                    None if held => this.release_queue(&id, cx),
                    error => this.resumed(&id, error, cx),
                },
            );
        };
        let id = thread.clone();
        self.settle_next_turn(&thread, mode, cx, move |this, error, cx| match error {
            None => start(this, cx),
            error => this.resumed(&id, error, cx),
        });
    }

    /// `persistThreadSettingsForNextTurn`: the open thread takes the branch its checkout is on now
    /// and the mode picked for the turn, one after the other. Then `done`, with what went wrong.
    pub(super) fn settle_next_turn(
        &mut self,
        thread: &ThreadId,
        mode: RuntimeMode,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Option<String>, &mut Context<Self>) + 'static,
    ) {
        let now = crate::time::iso_from_ms(crate::time::now_ms());
        let mut changes = Vec::new();
        if let Some(detail) = &self.thread.read(cx).detail
            && detail.thread.id == *thread
        {
            let branch = self.moved_branch.as_ref().filter(|(of, _)| of == thread);
            if let Some((_, branch)) = branch {
                let fields = json!({"branch": branch, "worktreePath": null});
                changes.push(("thread.metadata.update", fields));
            }
            if detail.thread.runtime_mode != mode {
                let fields = json!({"runtimeMode": mode, "createdAt": now});
                changes.push(("thread.runtime-mode.set", fields));
            }
            if detail.thread.interaction_mode != InteractionMode::Default {
                let fields = json!({"interactionMode": "default", "createdAt": now});
                changes.push(("thread.interaction-mode.set", fields));
            }
        }
        self.settle_changes(thread.clone(), changes.into_iter(), cx, Box::new(done));
    }

    fn settle_changes(
        &mut self,
        thread: ThreadId,
        mut changes: std::vec::IntoIter<(&'static str, Value)>,
        cx: &mut Context<Self>,
        done: Settled,
    ) {
        let Some((kind, fields)) = changes.next() else {
            return done(self, None, cx);
        };
        let id = thread.clone();
        self.thread_command(kind, &id, fields, cx, move |this, error, cx| match error {
            None => this.settle_changes(thread, changes, cx, done),
            error => done(this, error, cx),
        });
    }

    fn release_queue(&mut self, thread: &ThreadId, cx: &mut Context<Self>) {
        let id = thread.clone();
        self.thread_command(
            "queue.resume",
            thread,
            json!({}),
            cx,
            move |this, error, cx| {
                this.resumed(&id, error, cx);
            },
        );
    }

    fn resumed(&mut self, thread: &ThreadId, error: Option<String>, cx: &mut Context<Self>) {
        self.resuming.remove(thread);
        if let Some(error) = error {
            self.fail(thread, error, cx);
        }
        cx.notify();
    }

    /// `failure` titles the toast of an error; the error itself does without one.
    pub fn queue_command(
        &mut self,
        kind: &'static str,
        thread: &ThreadId,
        fields: Value,
        failure: Option<&'static str>,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Context<Self>) + 'static,
    ) {
        self.thread_command(kind, thread, fields, cx, move |_, error, cx| {
            if let Some(error) = error {
                use crate::toast::{Kind, Toast, show};
                show(
                    match failure {
                        Some(failure) => Toast::new(Kind::Error, failure).description(error),
                        None => Toast::new(Kind::Error, error),
                    },
                    cx,
                );
            }
            done(cx);
        });
    }

    /// Sends a slash command on its own, past the composer.
    pub fn send_command(&mut self, text: &'static str, cx: &mut Context<Self>) {
        let message = Outgoing {
            text: text.to_owned(),
            context: None,
            attachments: Vec::new(),
            reply: None,
            fresh: false,
            compact: false,
            delivery: Delivery::Auto,
        };
        self.send(message, None, Intent::Foreground, cx);
    }

    /// `interruptThreadTurn` with nothing running: ends the last run's background work, or the
    /// pull request watches when nothing else is left.
    pub fn stop_background(&mut self, cx: &mut Context<Self>) {
        let model = self.thread.read(cx);
        let Some(detail) = &model.detail else { return };
        let thread = detail.thread.id.clone();
        let tasks = (self.shell.threads.get(&thread))
            .map(crate::thread_end::background_tasks)
            .unwrap_or_default();
        let watches = tasks.iter().all(|task| {
            let id = task["taskId"].as_str().unwrap_or_default();
            id.starts_with("pull-request-watch:")
        });
        let commands: Vec<(&str, Value)> = if watches {
            let links = detail.thread.extra.get("pullRequests");
            let links = links.and_then(Value::as_array).into_iter().flatten();
            links
                .filter(|link| !link["watch"].is_null())
                .map(|link| {
                    let fields = json!({
                        "host": link["host"],
                        "repository": link["repository"],
                        "number": link["number"],
                        "watching": false,
                    });
                    ("thread.pull-request.watch", fields)
                })
                .collect()
        } else {
            let run = detail.runs.iter().max_by_key(|run| run.ordinal);
            let fields = run.map(|run| json!({ "runId": run.id, "holdQueue": true }));
            fields
                .map(|fields| ("run.interrupt", fields))
                .into_iter()
                .collect()
        };
        for (kind, fields) in commands {
            let failing = thread.clone();
            self.thread_command(kind, &thread, fields, cx, move |this, error, cx| {
                if let Some(error) = error {
                    this.fail(&failing, error, cx);
                }
            });
        }
    }

    /// Saves what the composer holds for a queued message.
    pub fn edit_queued(
        &mut self,
        thread: &ThreadId,
        run: &str,
        message: &Outgoing,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Option<SharedString>, &mut Context<Self>) + 'static,
    ) {
        let records = message.context.as_ref().map(|context| &context["records"]);
        let fields = json!({
            "runId": run,
            "text": message.body(),
            "attachments": message.wire(),
            "context": { "version": 1, "records": records.unwrap_or(&json!([])) },
        });
        self.thread_command(
            "queued-run.edit",
            thread,
            fields,
            cx,
            move |this, error, cx| {
                let failure = t("Could not save the edited queued message.");
                done(this, error.map(|_| failure.into()), cx);
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::is_command;

    #[test]
    fn a_path_is_no_command() {
        assert!(is_command("/context all", false));
        assert!(is_command(" /mcp:list ", false));
        assert!(!is_command("/src/a.ts", false));
        assert!(!is_command("/compact", true));
        assert!(!is_command("see /compact", false));
    }
}
