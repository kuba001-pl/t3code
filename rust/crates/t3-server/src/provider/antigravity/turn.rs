//! One Antigravity turn. agy goes on after its prompt was answered: with commands and timers, with
//! subagents, and with replies nobody asked for. `usage_update` ends each reply, prompts sent
//! meanwhile steer it, and T3 decides from the agent's own records when the turn is over
//! (`followPrompt`, `finalizeTurn` and what runs between them in Node's ACP adapter).

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::super::acp::{AcpError, Inbound};
use super::super::acp_adapter::{self, AcpTurn, PendingRequest};
use super::super::acp_elicitation::Form;
use super::super::acp_tools::ToolState;
use super::super::app_context::Offer;
use super::super::failure::Failure;
use super::super::{
    AcpPrompt, ActiveTurn, BUSY_PROMPT_RETRY, BackgroundWait, CANCEL_TIMEOUT, Ending, PromptSteer, Providers,
    Session, StopAnswer, TurnStart, Writer, acp_subagents, acp_wake, agent_mode_changes, conclude,
    forget_usage, handle_inbound, launch_phase, lock, permission_answer, settled_by_command,
    skipped_mcp_servers_notice, steer_item_update, superseded, takes_notes, thread_state_update,
    used_tokens,
};
use super::live::{self, Live};
use super::outcome::{Hidden, Outcome, Watch};
use super::protocol::{self, Boundary, SteerBoundary, Steers};
use super::{profile_mcp, work};
use crate::orchestration::sink::Event;
use crate::orchestration::str_field;
use crate::time::now_ms;

/// `ACP_DEFERRED_FINALIZE_DEBOUNCE` and `ACP_UNREQUESTED_CANCEL_EXIT_GRACE`.
const SETTLE_AFTER: Duration = Duration::from_secs(3);
/// `ACP_OPEN_REPLY_QUIET_LIMIT`.
const OPEN_REPLY_LIMIT: Duration = Duration::from_mins(2);
/// `unsettledReplyVerifyGrace`.
const VERIFY_AFTER: Duration = Duration::from_secs(10);
/// How long a look into the agent's records may hold a turn up.
const READ_LIMIT: Duration = Duration::from_secs(5);
/// `postSettleCommandHold`: agy sometimes loses the end of a background command.
const COMMAND_HOLD_MS: i64 = 30 * 60_000;
/// `promptInactivityTimeout`.
const SILENCE_MS: i64 = 15 * 60_000;
const SILENCE_SLICE_MS: i64 = 60_000;
/// A timer this late means the computer slept.
const SLEEP_TOLERANCE_MS: i64 = 10_000;

const SILENT: &str = "Antigravity sent nothing for 15 minutes, so T3 Code stopped the turn and restarted the agent. Send a message to continue.";

fn after(ms: i64) -> Instant {
    Instant::now() + Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

async fn due(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// A look into the agent's records; `None` when it takes too long.
async fn look<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let read = tokio::task::spawn_blocking(read);
    tokio::time::timeout(READ_LIMIT, read).await.ok()?.ok()
}

fn is_running(tool: &ToolState) -> bool {
    tool.item_status(false) == "running"
}

/// `isDetachableOpenPromptCommand`.
fn is_detachable(tool: &ToolState) -> bool {
    is_running(tool) && protocol::command_outlives_prompt(tool)
}

/// `ACP_PROMPT_ACTIVITY_UPDATES`.
fn is_activity(update: &Value) -> bool {
    matches!(
        update["sessionUpdate"].as_str(),
        Some(
            "agent_message"
                | "agent_message_chunk"
                | "agent_thought"
                | "agent_thought_chunk"
                | "tool_call"
                | "tool_call_update"
                | "tool_call_content_chunk"
                | "terminal_output_chunk"
                | "terminal_update"
                | "plan"
                | "plan_update"
                | "plan_removed"
                | "compaction_update"
                | "compaction_summary_chunk"
        )
    )
}

/// A prompt on its way or waiting for an answer.
struct Wire {
    /// `None` while the agent is busy with something else and the prompt goes out again.
    id: Option<i64>,
    params: Value,
    parts: Option<AcpPrompt>,
    app_notes: Option<Offer>,
    /// The steering message it carries.
    steer: Option<String>,
}

/// A steering message (`PendingPromptSteer`).
struct Steer {
    message_id: String,
    /// It waits until the reply before it ends.
    waiting: bool,
    is_tracked: bool,
    is_pending: bool,
    released: bool,
    in_flight: bool,
    dispatched: bool,
}

/// `watchPromptInactivity`.
struct Silence {
    next: Instant,
    slice_started: i64,
    slice: i64,
    tokens: Option<HashSet<String>>,
}

#[derive(Default)]
struct Usage(Option<Map<String, Value>>);

impl Usage {
    /// `addAcpUsage`: a steered turn spans several prompts, each with its own counters.
    fn add(&mut self, usage: &Value) {
        let Some(usage) = usage.as_object() else {
            return;
        };
        let Some(total) = &mut self.0 else {
            self.0 = Some(usage.clone());
            return;
        };
        for key in [
            "inputTokens",
            "outputTokens",
            "thoughtTokens",
            "cachedReadTokens",
            "cachedWriteTokens",
        ] {
            let count = |usage: &Map<String, Value>| usage.get(key).and_then(Value::as_u64);
            let (left, right) = (count(total), count(usage));
            if left.is_some() || right.is_some() {
                let sum = left.unwrap_or(0) + right.unwrap_or(0);
                total.insert(key.into(), json!(sum));
            }
        }
    }

    /// `acpPerTurnPromptUsage` with `geminiUsage`: input is reported without what the cache read.
    fn report(&self, completed: bool, has_subagents: bool, model: Option<&str>) -> Value {
        let Some(usage) = &self.0 else {
            let mut report = json!({"usageScope": "main_agent", "usageStatus": "unavailable",
                "hasSubagents": has_subagents});
            if let Some(model) = model {
                report["models"] = json!([model]);
            }
            return report;
        };
        let count = |key: &str| usage.get(key).and_then(Value::as_u64);
        let cached = count("cachedReadTokens");
        let input = count("inputTokens").unwrap_or(0) + cached.unwrap_or(0);
        let output = count("outputTokens").unwrap_or(0);
        let mut report = json!({
            "usageScope": "main_agent",
            "usageStatus": if completed { "complete" } else { "partial" },
            "hasSubagents": has_subagents,
            "inputTokens": input,
            "outputTokens": output,
        });
        if let Some(cached) = cached {
            report["cachedInputTokens"] = json!(cached.min(input));
        }
        if let Some(written) = count("cachedWriteTokens") {
            report["cacheCreationTokens"] =
                json!(written.min(input - cached.unwrap_or(0).min(input)));
        }
        if let Some(thought) = count("thoughtTokens") {
            report["reasoningTokens"] = json!(thought.min(output));
        }
        if let Some(model) = model {
            report["models"] = json!([model]);
        }
        report
    }
}

/// How the turn ends.
struct End {
    status: &'static str,
    failure: Option<Value>,
    /// The next message starts a fresh session with the thread's context.
    broken: bool,
    /// The prompt got no answer.
    errored: bool,
    /// The agent process went away.
    gone: bool,
}

impl End {
    fn with(status: &'static str) -> Self {
        Self {
            status,
            failure: None,
            broken: false,
            errored: false,
            gone: false,
        }
    }

    fn failed(failure: Value) -> Self {
        Self {
            failure: Some(failure),
            ..Self::with("failed")
        }
    }

    fn hidden(hidden: Hidden) -> Self {
        Self {
            broken: hidden.broken,
            ..Self::failed(hidden.failure)
        }
    }
}

/// The channels a turn listens on.
pub(in super::super) struct Inputs {
    pub inbound: mpsc::UnboundedReceiver<Inbound>,
    pub interrupts: mpsc::UnboundedReceiver<StopAnswer>,
    pub steers: mpsc::UnboundedReceiver<PromptSteer>,
    pub waits: mpsc::UnboundedReceiver<BackgroundWait>,
}

struct Run {
    providers: Arc<Providers>,
    session: Arc<Session>,
    live: Arc<Live>,
    active: Arc<ActiveTurn>,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    writer: Writer,
    start: TurnStart,
    turn: AcpTurn,
    root: String,
    /// The prompt whose answer settles the turn; `None` once it came.
    wire: Option<Wire>,
    /// Prompts a steer took over from.
    older: Vec<Wire>,
    usage: Usage,
    watch: Option<Watch>,
    /// The check of the turn's first prompt (`turnOutcomeCheck`).
    first_watch: Option<Watch>,
    /// A failed prompt was already sent on once.
    resumed: bool,
    /// How the answered prompt ended (`promptSettledStatus`).
    settled: Option<&'static str>,
    /// The agent is in the middle of a reply.
    reply_open: bool,
    boundary: SteerBoundary,
    /// The reply that ended while a steer waited (`completedPreSteerStep`).
    reply_complete: Option<Option<String>>,
    steers: Vec<Steer>,
    /// Wall clock, as host sleep is not agent silence.
    last_progress: i64,
    resend_at: Option<Instant>,
    /// When the turn ends unless more comes, and whether a reply was open when that was decided.
    finalize_at: Option<(Instant, bool)>,
    grace_at: Option<Instant>,
    verify_at: Option<Instant>,
    /// `schedulePostSettleHoldExpiry`: the next look, and since when it was quiet.
    hold: Option<(Instant, i64)>,
    silence: Option<Silence>,
    /// Until when a stopped prompt may still end by itself, and who waits for it.
    cancelled: Option<(Instant, StopAnswer)>,
    flush_at: Option<Instant>,
    child_flush_at: Option<Instant>,
    /// The user stopped the turn, instead of a steer replacing it.
    stopped: bool,
    /// The next turn launches a new agent.
    retire: bool,
    settled_by_stop: bool,
    end: Option<End>,
}

pub(in super::super) async fn run(
    providers: Arc<Providers>,
    session: Arc<Session>,
    live: Arc<Live>,
    active: Arc<ActiveTurn>,
    inputs: Inputs,
    start: TurnStart,
    prompt: Option<AcpPrompt>,
) {
    let engine = providers.engine.clone();
    let writer = Writer::new(engine.clone(), start.started.streaming);
    let mut turn = AcpTurn::new(start.ctx.clone()).with_session(session.work.clone());
    turn.context_used = used_tokens(&start.turn_thread);
    live.adopt(&mut turn);
    let run_id = start.started.run_id.clone();
    let run = Run {
        root: session.native_id(),
        providers,
        session,
        live,
        active,
        inbound: inputs.inbound,
        writer,
        start,
        turn,
        wire: None,
        older: Vec::new(),
        usage: Usage::default(),
        watch: None,
        first_watch: None,
        resumed: false,
        settled: None,
        reply_open: false,
        boundary: SteerBoundary::default(),
        reply_complete: None,
        steers: Vec::new(),
        last_progress: 0,
        resend_at: None,
        finalize_at: None,
        grace_at: None,
        verify_at: None,
        hold: None,
        silence: None,
        cancelled: None,
        flush_at: None,
        child_flush_at: None,
        stopped: false,
        retire: false,
        settled_by_stop: false,
        end: None,
    };
    // Stop that found no provider turn settles the run itself; the turn then stops at once.
    let stopped = settled_by_command(&engine, &run_id);
    run.follow(prompt, inputs.interrupts, inputs.steers, inputs.waits, stopped)
        .await;
}

impl Run {
    async fn follow(
        mut self,
        prompt: Option<AcpPrompt>,
        mut interrupts: mpsc::UnboundedReceiver<StopAnswer>,
        mut steers: mpsc::UnboundedReceiver<PromptSteer>,
        mut waits: mpsc::UnboundedReceiver<BackgroundWait>,
        stopped: impl Future<Output = ()>,
    ) {
        tokio::pin!(stopped);
        if let Some(notice) =
            skipped_mcp_servers_notice(&self.providers, &self.session, &self.turn)
        {
            self.emit(vec![notice]);
        }
        if self.turn.has_idle_children() {
            self.reconcile(false);
        }
        if let Some(prompt) = prompt {
            self.begin(prompt, &mut interrupts).await;
        }
        while self.end.is_none() {
            self.arm_flushes();
            let child_read = self.turn.next_child_read();
            tokio::select! {
                biased;
                Some(answer) = interrupts.recv() => self.interrupt(answer).await,
                () = &mut stopped, if !self.settled_by_stop => {
                    self.settled_by_stop = true;
                    let answer = tokio::sync::oneshot::channel().0;
                    self.interrupt(answer).await;
                }
                () = due(self.flush_at) => {
                    self.flush_at = None;
                    let events = self.turn.flush_text();
                    self.emit(events);
                }
                () = due(self.child_flush_at) => {
                    self.child_flush_at = None;
                    let events = self.turn.flush_child_text();
                    self.emit(events);
                }
                Some(steer) = steers.recv() => self.steer(steer).await,
                Some(wait) = waits.recv() => self.wait_for_tasks(wait),
                message = self.inbound.recv() => match message {
                    Some(message) => self.message(message).await,
                    None => self.exited().await,
                },
                () = self.active.answered.notified() => self.request_closed(),
                () = due(child_read) => self.read_children(),
                () = due(self.resend_at) => self.resend().await,
                () = due(self.finalize_at.map(|(at, _)| at)) => self.settle_if_quiet().await,
                () = due(self.grace_at) => {
                    self.grace_at = None;
                    self.end_as_settled();
                }
                () = due(self.verify_at) => self.verify().await,
                () = due(self.cancelled.as_ref().map(|(at, _)| *at)) => {
                    self.retire_deaf().await;
                }
                () = due(self.hold.map(|(at, _)| at)) => self.hold_over(),
                () = due(self.silence.as_ref().map(|silence| silence.next)) => {
                    self.check_silence().await;
                }
            }
        }
        self.finish().await;
    }

    fn emit(&mut self, events: Vec<Event>) {
        let events = self.turn.without_stored_nodes(events);
        self.writer.emit(events);
    }

    fn end(&mut self, end: End) {
        if self.end.is_none() {
            self.end = Some(end);
        }
    }

    fn end_as_settled(&mut self) {
        self.end(End::with(self.settled.unwrap_or("completed")));
    }

    fn arm_flushes(&mut self) {
        let in_ms = |ms| Some(Instant::now() + Duration::from_millis(ms));
        if self.flush_at.is_none() && self.turn.has_dirty_text() {
            self.flush_at = in_ms(acp_adapter::TEXT_FLUSH_INTERVAL_MS);
        }
        if self.child_flush_at.is_none() && self.turn.has_dirty_child_text() {
            self.child_flush_at = in_ms(acp_subagents::CHILD_TEXT_FLUSH_INTERVAL_MS);
        }
    }

    // Prompts.

    async fn begin(
        &mut self,
        mut prompt: AcpPrompt,
        interrupts: &mut mpsc::UnboundedReceiver<StopAnswer>,
    ) {
        let profile = self.live.instance.profile.clone();
        if self.live.take_resumed()
            && self.start.started.run["restartContinuationOfRunId"].is_string()
        {
            // agy goes on by itself with a session it resumes, before T3's tools are attached.
            let (profile, root) = (profile.clone(), self.root.clone());
            let read = move || work::detached_children(&profile, &root).is_empty();
            if look(read).await.unwrap_or(true) {
                self.cancel_prompt().await;
            }
        }
        let live = self.live.clone();
        if let Some(log) = live.waits_for_mcp() {
            tokio::select! {
                () = profile_mcp::wait(&profile, log) => live.mcp_checked(),
                Some(answer) = interrupts.recv() => return self.interrupt(answer).await,
            }
        }
        let watch = self.start_watch().await;
        self.first_watch.clone_from(&watch);
        self.watch = watch;
        let tokens = self.background().await.map(|activity| activity.tokens);
        let params = json!({"sessionId": self.root, "prompt": prompt.blocks});
        let wire = Wire {
            id: None,
            params,
            app_notes: prompt.app_notes.take(),
            parts: Some(prompt),
            steer: None,
        };
        if self.send(wire).await {
            self.watch_silence(tokens);
        }
    }

    async fn start_watch(&self) -> Option<Watch> {
        let (profile, root) = (self.live.instance.profile.clone(), self.root.clone());
        let first = self.first_watch.clone();
        look(move || Watch::start(&profile, &root, first.as_ref())).await
    }

    async fn background(&self) -> Option<work::Activity> {
        let (profile, root) = (self.live.instance.profile.clone(), self.root.clone());
        let started_at = self.live.started_at;
        look(move || work::background_activity(&profile, &root, started_at))
            .await
            .flatten()
    }

    async fn pending_reply(&self) -> Option<bool> {
        let (profile, root) = (self.live.instance.profile.clone(), self.root.clone());
        look(move || work::pending_reply(&profile, &root)).await
    }

    async fn check(&self, stop_reason: &str, retired: bool) -> Option<Outcome> {
        let (watch, reason) = (self.watch.clone()?, stop_reason.to_owned());
        look(move || watch.check(&reason, retired)).await
    }

    /// Puts a prompt on the wire as the one that settles the turn, and answers whether it went out.
    async fn send(&mut self, mut wire: Wire) -> bool {
        self.live.prompt_starts();
        let params = wire.params.clone();
        let sent = self
            .session
            .client
            .request_in_order("session/prompt", params)
            .await;
        match sent {
            Ok(id) => {
                wire.id = Some(id);
                if let Some(steer) = wire.steer.as_deref().and_then(|id| self.steer_named(id)) {
                    steer.in_flight = true;
                    steer.dispatched = true;
                }
                self.wire = Some(wire);
                true
            }
            Err(error) => {
                self.unanswered(wire, error).await;
                false
            }
        }
    }

    async fn resend(&mut self) {
        self.resend_at = None;
        if let Some(wire) = self.wire.take() {
            self.send(wire).await;
        }
    }

    async fn cancel_prompt(&self) {
        let params = json!({"sessionId": self.root});
        let _ = self.session.client.notify("session/cancel", params).await;
    }

    async fn answered(&mut self, id: i64, result: Result<Value, AcpError>) {
        if let Some(at) = self.older.iter().position(|wire| wire.id == Some(id)) {
            let mut wire = self.older.remove(at);
            return match result {
                Ok(result) => self.took(&result, &mut wire),
                Err(_) => self.superseded(&mut wire).await,
            };
        }
        if self.wire.as_ref().is_none_or(|wire| wire.id != Some(id)) {
            lock(&self.session.held_prompts).remove(&id);
            return;
        }
        let Some(mut wire) = self.wire.take() else {
            return;
        };
        // The agent still ends its last turn (`isAgentBusyPromptError`).
        if !self.turn.interrupted
            && matches!(&result, Err(AcpError::Rpc { message, .. })
                if message.starts_with("Agent is already processing"))
        {
            wire.id = None;
            self.steer_refused(&wire).await;
            self.wire = Some(wire);
            self.resend_at = Some(Instant::now() + BUSY_PROMPT_RETRY);
            return;
        }
        match result {
            Ok(result) => {
                self.took(&result, &mut wire);
                self.settle(&result).await;
            }
            Err(error) => self.unanswered(wire, error).await,
        }
    }

    /// The agent took a prompt: its tokens count, and the notes in it are delivered unless the
    /// prompt was dropped.
    fn took(&mut self, result: &Value, wire: &mut Wire) {
        self.usage.add(&result["usage"]);
        let is_kept = takes_notes(result);
        if let Some(parts) = wire.parts.take().filter(|_| is_kept) {
            self.session.note_delivered(parts);
        }
        self.session
            .settle_app_notes(wire.app_notes.take(), is_kept && !self.turn.interrupted);
    }

    /// The answer to the turn's last prompt.
    async fn settle(&mut self, result: &Value) {
        self.silence = None;
        self.verify_at = None;
        if self.turn.interrupted {
            return self.end(End::with("interrupted"));
        }
        let stop_reason = str_field(result, "stopReason").unwrap_or_default();
        let outcome = if matches!(stop_reason, "error" | "cancelled") {
            None
        } else {
            self.check(stop_reason, false).await
        };
        if let Some(Outcome::Failed(hidden)) = outcome {
            if let Some(text) = hidden.resume_with
                && self.live.steers
                && !self.resumed
            {
                self.resumed = true;
                let retry = self.turn.on_failed_attempt(hidden.failure.clone());
                self.emit(retry);
                let blocks = vec![json!({"type": "text", "text": text})];
                if !self.send_steer(blocks, None, None).await {
                    self.end = None;
                    self.fail_hidden(hidden);
                }
                return;
            }
            return self.fail_hidden(hidden);
        }
        let kind = self.session.flavor.kind;
        if let Some(failure) = acp_adapter::stop_reason_failure(kind, result) {
            self.settled = Some("failed");
            let failed = self.turn.fail_open_tools();
            self.emit(failed);
            return self.end(End::failed(failure));
        }
        let status = if stop_reason == "cancelled" {
            "cancelled"
        } else {
            "completed"
        };
        self.settled = Some(status);
        self.reconcile(true);
        let completed = status == "completed";
        let deferred = self.is_deferred(|_| false);
        let waits = self.steers.iter().any(|steer| steer.waiting);
        // A reply may be on its way: the turn's own, or the one a waiting steer gets.
        let asks = completed && (!deferred || waits);
        let pending = asks && self.pending_reply().await.unwrap_or(false);
        if deferred || pending {
            if !pending {
                self.settle_steers(status).await;
            }
            let closed = self.turn.close_all_text();
            self.emit(closed);
            self.hold_commands();
            if pending {
                self.reply_open = true;
                self.boundary.reply_resumed();
                if !deferred {
                    self.schedule_settling();
                }
            }
        } else if completed {
            self.end(End::with(status));
        } else {
            // Nobody stopped this turn; if the agent exits now, its exit fails the turn.
            self.grace_at = Some(Instant::now() + SETTLE_AFTER);
        }
    }

    fn fail_hidden(&mut self, hidden: Hidden) {
        self.retire = true;
        self.settled = Some("failed");
        let failed = self.turn.fail_open_tools();
        self.emit(failed);
        self.end(End::hidden(hidden));
    }

    /// The turn's last prompt failed.
    async fn unanswered(&mut self, mut wire: Wire, error: AcpError) {
        self.session.settle_app_notes(wire.app_notes.take(), false);
        self.silence = None;
        self.verify_at = None;
        self.steer_refused(&wire).await;
        let gone = matches!(error, AcpError::Closed);
        if self.turn.interrupted {
            return self.end(End::with("interrupted"));
        }
        // A resumed prompt stands in for an outcome failure, which always restarts.
        self.retire |= self.resumed;
        let reason = if gone {
            self.session.client.exit_reason().await
        } else {
            String::new()
        };
        if gone {
            self.lose_agent();
        } else {
            let failed = self.turn.fail_unstarted_tools();
            self.emit(failed);
        }
        let kind = self.session.flavor.kind;
        self.end(End {
            errored: true,
            gone,
            ..End::failed(acp_adapter::prompt_failure(kind, &error, &reason))
        });
    }

    /// The agent process is gone and took everything with it (`clearTerminatedBackgroundWork`).
    fn lose_agent(&mut self) {
        self.session.gone.store(true, Ordering::SeqCst);
        self.older.clear();
        let mut events = self.turn.fail_open_tools();
        events.extend(self.turn.end_open_subagents("failed"));
        events.extend(self.live.end_work("failed"));
        let pending: Vec<PendingRequest> =
            lock(&self.active.pending).drain().map(|(_, p)| p).collect();
        for request in pending {
            events.extend(self.turn.cancel_events(&request));
        }
        self.emit(events);
        lock(&self.session.held_prompts).clear();
        let mut wake = lock(&self.session.wake);
        wake.buffer.clear();
        wake.reports.clear();
        wake.offered = false;
    }

    async fn exited(&mut self) {
        for mut wire in std::mem::take(&mut self.older) {
            self.superseded(&mut wire).await;
        }
        self.resend_at = None;
        if let Some(wire) = self.wire.take() {
            return self.unanswered(wire, AcpError::Closed).await;
        }
        let is_held = (self.settled == Some("cancelled") && !self.turn.interrupted)
            || self.is_deferred(|_| false)
            || self.reply_open;
        self.lose_agent();
        if is_held || self.settled.is_none() {
            let failure = Failure {
                class: Some("transport_error"),
                ..Failure::default()
            };
            self.end(End {
                errored: true,
                gone: true,
                ..End::failed(failure.build())
            });
        } else {
            self.end_as_settled();
        }
    }

    // What the agent sends.

    async fn message(&mut self, message: Inbound) {
        match message {
            Inbound::Response { id, result } => self.answered(id, result).await,
            Inbound::Exited => self.exited().await,
            Inbound::Notification { method, .. } if method == acp_wake::REPLAYED => {
                self.replayed().await;
            }
            Inbound::Notification { method, params } if method == "session/update" => {
                self.update(method, params).await;
            }
            Inbound::Request { id, method, params } => self.request(id, method, params).await,
            Inbound::Notification { .. } | Inbound::CaughtUp(_) => {}
        }
    }

    async fn update(&mut self, method: String, params: Value) {
        let session = str_field(&params, "sessionId").unwrap_or_default();
        let is_root = session == self.root;
        let update = &params["update"];
        if is_activity(update) && (is_root || self.turn.runs_session(session)) {
            self.last_progress = now_ms();
        }
        let call = str_field(update, "toolCallId").and_then(|id| self.turn.tool(id));
        let known_call = call.is_some();
        let is_command_progress = !self.reply_open
            && update["sessionUpdate"] == "tool_call_update"
            && matches!(update["status"].as_str(), None | Some("in_progress"))
            && call.is_some_and(is_detachable);
        let before = call.and_then(|call| call.status);
        let was_running = call.is_some_and(is_running);
        if is_activity(update) && !is_command_progress {
            self.verify_at = None;
        }
        let kind = str_field(update, "sessionUpdate").unwrap_or_default();
        let is_tool = matches!(kind, "tool_call" | "tool_call_update");
        let has_output = acp_wake::has_output(update);
        let message = Inbound::Notification {
            method,
            params: params.clone(),
        };
        if is_tool
            && !known_call
            && let Some(events) = self.live.released_update(&message)
        {
            return self.writer.emit(events);
        }
        if !is_root {
            let events = self.turn.on_session_update(&self.root, &params);
            return self.emit(events);
        }
        if kind == "usage_update" {
            self.reply_open = false;
            self.reconcile(true);
            self.schedule_settling();
            self.schedule_verification();
        } else if has_output && !is_command_progress {
            self.reply_open = true;
        }
        if has_output && !matches!(kind, "tool_call_update" | "plan" | "plan_update" | "plan_removed")
        {
            let recovered = self.turn.end_retry("completed");
            self.emit(recovered);
        }
        let steers = self.waiting_steers();
        let boundary = self
            .boundary
            .session_update(update, has_output, is_tool && known_call, steers);
        self.apply(boundary).await;
        if let Some(event) = thread_state_update(&mut self.start, &self.root, false, &message) {
            self.emit(vec![event]);
            self.turn.context_used = used_tokens(&self.start.turn_thread);
            return;
        }
        let events = self.turn.on_session_update(&self.root, &params);
        let wrote = !events.is_empty();
        self.emit(events);
        if std::mem::take(&mut self.turn.compacted) {
            forget_usage(&mut self.start);
            self.session.forget_delivered();
        }
        if !is_tool {
            return;
        }
        let call = str_field(update, "toolCallId").and_then(|id| self.turn.tool(id));
        if let Some(call) = call.filter(|call| protocol::may_change_subagents(call)) {
            let starts = !was_running && is_running(call);
            let ends = before != Some("completed") && call.status == Some("completed");
            if wrote && (starts || ends) {
                self.reconcile(true);
            }
        }
        if wrote {
            self.schedule_settling();
        }
    }

    /// The work the agent did on its own was given to this turn, which sends no prompt.
    async fn replayed(&mut self) {
        self.settled = Some("completed");
        self.reconcile(true);
        if self.start.replays == 0 && !self.start.offered {
            return self.end(End::with("completed"));
        }
        if self.start.replays == 0 {
            self.reply_open = true;
        }
        self.hold_commands();
        self.schedule_settling();
    }

    async fn request(&mut self, id: Value, method: String, params: Value) {
        let client = self.session.client.clone();
        let is_permission = method == "session/request_permission";
        if is_permission && params["sessionId"] != self.root.as_str() {
            let _ = client.respond(id, permission_answer(None)).await;
            return;
        }
        let steers = self.waiting_steers();
        if is_permission && self.turn.needs_answer(&params) {
            let call = str_field(&params["toolCall"], "toolCallId").unwrap_or_default();
            let is_known = self.turn.tool(call).is_some();
            let boundary = self.boundary.permission(is_known, steers);
            self.apply(boundary).await;
            if let Some((pending, events)) = self.turn.begin_choice(id.clone(), &params) {
                let request = str_field(&pending.request, "id").unwrap_or_default();
                lock(&self.active.pending).insert(request.to_owned(), pending);
                return self.emit(events);
            }
        }
        if method == "elicitation/create" && Form::of(&self.session.flavor.agent, &params).is_some()
        {
            let boundary = self.boundary.user_input(steers);
            self.apply(boundary).await;
        }
        let open = lock(&self.active.pending).len();
        {
            let writer = &self.writer;
            let request = Inbound::Request { id, method, params };
            handle_inbound(
                &self.providers,
                &mut self.turn,
                &self.active,
                &self.session,
                &self.root,
                request,
                &|events| writer.emit(events),
            )
            .await;
        }
        if lock(&self.active.pending).len() <= open {
            self.request_closed();
        }
    }

    /// The agent goes on with its reply once a request is answered.
    fn request_closed(&mut self) {
        self.last_progress = now_ms();
        self.reply_open = true;
        self.verify_at = None;
        self.boundary.reply_resumed();
        self.schedule_settling();
    }

    fn reconcile(&mut self, may_idle: bool) {
        if self.end.is_some() || self.turn.interrupted {
            return;
        }
        let events = tokio::task::block_in_place(|| self.turn.reconcile_children(may_idle));
        self.emit(events);
    }

    fn read_children(&mut self) {
        let (events, moved) = tokio::task::block_in_place(|| self.turn.read_children());
        self.emit(events);
        if moved {
            // The child may have been the last thing the turn waited for.
            let was_deferred = self.is_deferred(|_| false);
            self.reconcile(true);
            if was_deferred {
                self.schedule_settling();
            }
        }
    }

    // When the turn is over.

    /// `hasDeferredBackgroundWork`.
    fn is_deferred(&self, ignored: impl Fn(&ToolState) -> bool) -> bool {
        !lock(&self.active.pending).is_empty()
            || self.turn.has_children_at_work()
            || self.turn.tools().any(|tool| {
                is_running(tool)
                    && !ignored(tool)
                    && !self.turn.released.contains(&tool.id)
                    && protocol::outlives_prompt(tool)
            })
    }

    /// `promptInactivityPaused`.
    fn is_busy(&self, ignored: impl Fn(&ToolState) -> bool) -> bool {
        !lock(&self.active.pending).is_empty()
            || self.turn.has_children_at_work()
            || self.turn.tools().any(|tool| {
                !ignored(tool)
                    && matches!(tool.item_status(false), "pending" | "running" | "waiting")
            })
    }

    /// `scheduleDeferredFinalize`.
    fn schedule_settling(&mut self) {
        if self.settled.is_none() || self.turn.interrupted || self.is_deferred(|_| false) {
            return;
        }
        let wait = if self.reply_open {
            OPEN_REPLY_LIMIT
        } else {
            SETTLE_AFTER
        };
        self.grace_at = None;
        self.finalize_at = Some((Instant::now() + wait, self.reply_open));
    }

    async fn settle_if_quiet(&mut self) {
        let Some((_, was_open)) = self.finalize_at.take() else {
            return;
        };
        if self.settled.is_none() || self.turn.interrupted || self.is_deferred(|_| false) {
            return;
        }
        let pending = !was_open && self.pending_reply().await.unwrap_or(false);
        if !self.inbound.is_empty() {
            // What came during the look decides first.
            self.finalize_at = Some((Instant::now(), was_open));
        } else if pending {
            self.reply_open = true;
            self.boundary.reply_resumed();
            self.schedule_settling();
        } else {
            self.end_as_settled();
        }
    }

    /// `schedulePostSettleHoldExpiry`.
    fn hold_commands(&mut self) {
        if self.hold.is_none() {
            self.hold = Some((after(COMMAND_HOLD_MS), now_ms()));
        }
    }

    fn hold_over(&mut self) {
        let Some((_, quiet_since)) = self.hold else {
            return;
        };
        let quiet_since = quiet_since.max(self.last_progress);
        let now = now_ms();
        let left = quiet_since + COMMAND_HOLD_MS - now;
        if left > 0 {
            self.hold = Some((after(left), quiet_since));
        } else if self.turn.tools().any(is_detachable) && !self.is_deferred(is_detachable) {
            self.end_as_settled();
        } else {
            // Something else still holds the turn; silence counts again once it clears.
            self.hold = Some((after(COMMAND_HOLD_MS), now));
        }
    }

    /// Whether an unanswered prompt may be checked for a finished reply.
    fn may_be_finished(&self) -> bool {
        let detaches = self.live.steers;
        let ignored = |tool: &ToolState| detaches && is_detachable(tool);
        self.settled.is_none()
            && !self.turn.interrupted
            && !self.reply_open
            && self.watch.is_some()
            && self.wire.as_ref().is_some_and(|wire| wire.id.is_some())
            && !self.steers.iter().any(|steer| steer.waiting)
            && !self.is_deferred(ignored)
            && !self.is_busy(ignored)
    }

    /// `scheduleUnsettledReplyVerification`.
    fn schedule_verification(&mut self) {
        self.verify_at = self
            .may_be_finished()
            .then(|| Instant::now() + VERIFY_AFTER);
    }

    /// `retireFinishedSilentPrompt`: agy ended its reply but never answered the prompt.
    async fn verify(&mut self) {
        self.verify_at = None;
        let activity = self.background().await;
        self.reconcile(true);
        if !self.may_be_finished()
            || self.check("end_turn", true).await != Some(Outcome::Completed)
            || self.pending_reply().await.unwrap_or(true)
        {
            return;
        }
        if !self.inbound.is_empty() {
            self.verify_at = Some(after(10));
            return;
        }
        let detaches = self.live.steers;
        let commands: Vec<String> = self
            .turn
            .tools()
            .filter(|tool| detaches && is_detachable(tool))
            .map(|tool| tool.id.clone())
            .collect();
        if !commands.is_empty() || (detaches && self.live.has_released()) {
            let new: Vec<String> = commands
                .into_iter()
                .filter(|id| self.turn.released.insert(id.clone()))
                .collect();
            self.live.await_released(&new);
            return self.end(End::with("completed"));
        }
        // A restart would kill the agent's own swarm; the wait for silence goes on watching it.
        if activity.is_some() {
            return;
        }
        eprintln!("antigravity: a prompt was settled after its reply, without an answer");
        self.retire_agent().await;
        self.end(End::with("completed"));
    }

    async fn retire_agent(&mut self) {
        self.retire = true;
        self.session.gone.store(true, Ordering::SeqCst);
        self.session.client.kill().await;
        self.cancel_requests(false).await;
    }

    fn watch_silence(&mut self, tokens: Option<HashSet<String>>) {
        let now = now_ms();
        self.last_progress = now;
        self.silence = Some(Silence {
            next: after(SILENCE_SLICE_MS),
            slice_started: now,
            slice: SILENCE_SLICE_MS,
            tokens,
        });
    }

    /// `watchPromptInactivity` and `retireInactivePrompt`.
    async fn check_silence(&mut self) {
        let Some(silence) = &mut self.silence else {
            return;
        };
        let now = now_ms();
        if now - silence.slice_started > silence.slice + SLEEP_TOLERANCE_MS {
            self.last_progress = now;
        }
        if self.last_progress + SILENCE_MS <= now {
            let activity = self.background().await;
            if self.turn.interrupted || self.wire.is_none() {
                self.silence = None;
                return;
            }
            let (holds, tokens) = match activity {
                Some(activity) => (activity.holds, Some(activity.tokens)),
                None => (false, None),
            };
            let is_busy = self.is_busy(|_| false);
            let Some(silence) = &mut self.silence else {
                return;
            };
            let before = std::mem::replace(&mut silence.tokens, tokens);
            let advanced = silence.tokens.iter().flatten().any(|token| {
                before
                    .as_ref()
                    .is_none_or(|before| !before.contains(token))
            });
            if !self.inbound.is_empty() || holds || advanced || is_busy {
                self.last_progress = now_ms();
            } else {
                let had_work = silence.tokens.is_some();
                return self.retire_silent(had_work).await;
            }
        }
        let now = now_ms();
        let slice = (self.last_progress + SILENCE_MS - now).clamp(1, SILENCE_SLICE_MS);
        if let Some(silence) = &mut self.silence {
            silence.next = after(slice);
            silence.slice_started = now;
            silence.slice = slice;
        }
    }

    async fn retire_silent(&mut self, had_work: bool) {
        eprintln!("antigravity: a prompt had no sign of life for 15 minutes");
        self.silence = None;
        self.retire_agent().await;
        let failed = self.turn.fail_open_tools();
        self.emit(failed);
        let end = match self.check("end_turn", true).await {
            Some(Outcome::Completed) if !had_work => End::with("completed"),
            Some(Outcome::Failed(hidden)) => End::hidden(hidden),
            _ => End::failed(
                Failure {
                    class: Some("provider_error"),
                    message: Some(SILENT),
                    ..Failure::default()
                }
                .build(),
            ),
        };
        self.end(end);
    }

    /// `awaitBackgroundTasks`: agy's calls carry no task id, so any id matches while one runs.
    fn wait_for_tasks(&mut self, wait: BackgroundWait) {
        let released = &self.turn.released;
        let running = self
            .turn
            .tools()
            .filter(|tool| is_running(tool) && protocol::outlives_prompt(tool))
            .filter(|tool| wait.awaited || !released.contains(&tool.id));
        let running: Vec<String> = running.map(|tool| tool.id.clone()).collect();
        let matched = !running.is_empty();
        for id in running {
            if wait.awaited {
                self.turn.released.remove(&id);
            } else {
                self.turn.released.insert(id);
            }
        }
        if matched && !wait.awaited {
            self.schedule_settling();
            self.schedule_verification();
        }
        let _ = wait.matched.send(matched);
    }

    // Steering.

    fn steer_named(&mut self, message_id: &str) -> Option<&mut Steer> {
        let mut steers = self.steers.iter_mut();
        steers.find(|steer| steer.message_id == message_id)
    }

    fn waiting_steers(&self) -> Steers {
        Steers {
            pending: self.steers.iter().any(|steer| steer.waiting),
            reply_complete: self.reply_complete.is_some(),
        }
    }

    async fn steer(&mut self, steer: PromptSteer) {
        let sent = if self.turn.interrupted {
            self.session.settle_app_notes(steer.app_notes, false);
            false
        } else {
            self.send_steer(steer.blocks, steer.app_notes, Some(steer.message_id))
                .await
        };
        let _ = steer.sent.send(sent);
    }

    /// `steerWithPrompt`: a prompt that carries the turn on, also past one that settled.
    /// `message_id` is `None` for a prompt of T3's own.
    async fn send_steer(
        &mut self,
        blocks: Vec<Value>,
        app_notes: Option<Offer>,
        message_id: Option<String>,
    ) -> bool {
        let watch = self.start_watch().await;
        if self.first_watch.is_none() {
            self.first_watch.clone_from(&watch);
        }
        let was_answered = self.wire.is_none();
        let was_settled = self.settled.take().is_some();
        self.finalize_at = None;
        self.grace_at = None;
        self.verify_at = None;
        self.resend_at = None;
        if let Some(message_id) = &message_id {
            let reply = self.turn.last_reply();
            let is_open = reply.as_ref().is_some_and(|reply| !self.turn.is_final(reply));
            let waits = self.waiting_steers().pending;
            let boundary = self
                .boundary
                .steer_queued(was_answered || was_settled, waits, is_open);
            if boundary == Boundary::FinishPriorReply
                && let Some(reply) = &reply
            {
                let finished = self.turn.finish_reply(reply);
                self.emit(finished);
            }
            let defers = boundary == Boundary::Defer;
            self.steers.push(Steer {
                message_id: message_id.clone(),
                waiting: defers,
                is_tracked: defers,
                is_pending: false,
                released: false,
                in_flight: false,
                dispatched: false,
            });
        }
        self.watch = watch;
        let is_new_watch = was_answered || self.silence.is_none();
        let tokens = if is_new_watch {
            self.background().await.map(|activity| activity.tokens)
        } else {
            None
        };
        if let Some(mut before) = self.wire.take() {
            if before.id.is_some() {
                self.older.push(before);
            } else {
                self.superseded(&mut before).await;
            }
        }
        let wire = Wire {
            id: None,
            params: json!({"sessionId": self.root, "prompt": blocks}),
            app_notes,
            parts: None,
            steer: message_id.clone(),
        };
        if !self.send(wire).await {
            return false;
        }
        if is_new_watch {
            self.watch_silence(tokens);
        }
        if let Some(id) = message_id
            && self.steer_named(&id).is_some_and(|steer| steer.waiting)
        {
            self.say_pending(&id).await;
        }
        true
    }

    async fn apply(&mut self, boundary: Boundary) {
        match boundary {
            Boundary::Nothing | Boundary::FinishPriorReply | Boundary::Defer => {}
            Boundary::MarkReplyComplete => {
                self.reply_complete = Some(self.turn.last_reply());
            }
            Boundary::FinishReply => {
                if let Some(reply) = self.turn.last_reply() {
                    let finished = self.turn.finish_reply(&reply);
                    self.emit(finished);
                }
            }
            Boundary::ReleaseDeferred => self.release_steers().await,
        }
    }

    /// `releaseDeferredPromptSteers`: the reply to the waiting steers begins.
    async fn release_steers(&mut self) {
        let Some(reply) = self.reply_complete.take() else {
            return;
        };
        let ready: Vec<String> = self
            .steers
            .iter()
            .filter(|steer| steer.waiting && steer.in_flight)
            .map(|steer| steer.message_id.clone())
            .collect();
        if ready.is_empty() {
            return;
        }
        let ended = match reply {
            Some(reply) => self.turn.finish_reply(&reply),
            None => self.turn.close_all_text(),
        };
        self.emit(ended);
        for id in ready {
            self.say_pending(&id).await;
            if let Some(steer) = self.steer_named(&id) {
                steer.waiting = false;
                steer.released = true;
            }
            self.steer_status(&id, "completed", true).await;
        }
    }

    /// The steering message again, with whether the agent read it.
    async fn steer_status(&mut self, message_id: &str, status: &str, at_prompt_start: bool) {
        self.writer.flush().await;
        let started = &self.start.started;
        let event = steer_item_update(
            &self.providers.engine,
            &started.thread_id,
            &started.run_id,
            message_id,
            status,
            at_prompt_start,
            &started.driver,
            &started.instance_id,
        )
        .await;
        self.writer.emit(event.into_iter().collect());
    }

    async fn say_pending(&mut self, message_id: &str) {
        let is_new = self
            .steer_named(message_id)
            .is_some_and(|steer| !std::mem::replace(&mut steer.is_pending, true));
        if is_new {
            self.steer_status(message_id, "pending", false).await;
        }
    }

    /// The agent refused the prompt of a steer that is still the turn's last.
    async fn steer_refused(&mut self, wire: &Wire) {
        let Some(id) = &wire.steer else {
            return;
        };
        let Some(steer) = self.steer_named(id).filter(|steer| steer.is_tracked) else {
            return;
        };
        steer.in_flight = false;
        // An earlier reply may have released this steer while its prompt was on the way.
        if std::mem::take(&mut steer.released) {
            steer.is_pending = false;
            steer.waiting = true;
            let id = id.clone();
            self.say_pending(&id).await;
        }
    }

    /// A prompt failed after a later steer took over from it.
    async fn superseded(&mut self, wire: &mut Wire) {
        self.session.settle_app_notes(wire.app_notes.take(), false);
        let Some(id) = &wire.steer else {
            return;
        };
        let Some(steer) = self.steer_named(id) else {
            return;
        };
        steer.waiting = false;
        if !steer.dispatched {
            return;
        }
        if std::mem::take(&mut steer.released) || !steer.is_tracked {
            steer.is_pending = false;
        }
        self.say_pending(id).await;
    }

    /// `settlePendingPromptSteers`: what the agent took counts as read once the turn completes;
    /// the rest goes back to the queue.
    async fn settle_steers(&mut self, status: &str) {
        self.reply_complete = None;
        let mut waiting = Vec::new();
        for steer in &mut self.steers {
            if std::mem::take(&mut steer.waiting) {
                let read = status == "completed" && steer.in_flight;
                waiting.push((
                    steer.message_id.clone(),
                    read,
                    steer.is_pending,
                    steer.dispatched,
                ));
            }
        }
        for (id, read, is_pending, dispatched) in waiting {
            if read && is_pending {
                self.steer_status(&id, "completed", false).await;
            } else if !read && dispatched {
                self.say_pending(&id).await;
            }
        }
    }

    // The end.

    async fn cancel_requests(&mut self, answers: bool) {
        let pending: Vec<PendingRequest> =
            lock(&self.active.pending).drain().map(|(_, p)| p).collect();
        for request in pending {
            if answers {
                let answer = acp_adapter::cancelled_result(&request);
                let id = request.transport_id.clone();
                let _ = self.session.client.respond(id, answer).await;
            }
            let cancelled = self.turn.cancel_events(&request);
            self.emit(cancelled);
        }
    }

    async fn interrupt(&mut self, answer: StopAnswer) {
        if self.end.is_some() {
            return;
        }
        let replaced = superseded(&self.providers.engine, &self.start.started).await;
        self.turn.interrupted = true;
        if !replaced {
            self.stopped = true;
            self.retire = true;
            self.live.quarantine();
            let mut wake = lock(&self.session.wake);
            wake.buffer.clear();
            wake.reports.clear();
            wake.offered = false;
        }
        self.cancel_requests(true).await;
        let is_waiting = self.wire.as_ref().is_some_and(|wire| wire.id.is_some());
        if self.settled.is_none() && is_waiting {
            self.cancel_prompt().await;
            let at = match self.cancelled.take() {
                Some((at, _)) => at,
                None => Instant::now() + CANCEL_TIMEOUT,
            };
            self.cancelled = Some((at, answer));
            return;
        }
        if !replaced {
            // Its prompt was answered, and work it left running held the turn open.
            self.cancel_prompt().await;
        }
        self.end(End::with("interrupted"));
    }

    /// The agent ignored the cancel.
    async fn retire_deaf(&mut self) {
        let Some((_, answer)) = self.cancelled.take() else {
            return;
        };
        self.retire = true;
        self.session.gone.store(true, Ordering::SeqCst);
        self.session.stop_deaf(answer).await;
        self.end(End::with("interrupted"));
    }

    /// `finalizeTurn`.
    async fn finish(mut self) {
        let Some(End {
            status,
            failure,
            broken,
            errored,
            gone,
        }) = self.end.take()
        else {
            return;
        };
        let (status, failure) = if self.turn.interrupted {
            ("interrupted", None)
        } else {
            (status, failure)
        };
        let closing = self.providers.closing.load(Ordering::SeqCst);
        // A turn the shutdown's kill ended reports nothing: the shutdown settles it.
        if errored && closing {
            *lock(&self.session.active) = None;
            return self.writer.finish(Vec::new(), Vec::new()).await;
        }
        let completed = status == "completed";
        let mut events = self.turn.settle_children(status);
        match status {
            "completed" => events.extend(self.turn.complete_open_tools()),
            "interrupted" | "cancelled" => events.extend(self.turn.interrupt_open_tools()),
            _ => {}
        }
        if self.stopped {
            events.extend(self.turn.end_open_subagents("interrupted"));
            let _ = self.turn.take_idle_children();
        }
        self.emit(events);
        self.settle_steers(status).await;
        let mut events = self.turn.close_all_text();
        if completed {
            events.extend(self.turn.mark_final_replies());
        }
        events.extend(self.turn.flush_child_text());
        if status != "failed" {
            events.extend(self.turn.end_retry(status));
        }
        if std::mem::take(&mut self.turn.compacted) {
            forget_usage(&mut self.start);
            self.session.forget_delivered();
        }
        if completed && let Some(command) = &self.start.compact_command {
            let is_bare = command.eq_ignore_ascii_case("/compact");
            self.session.forget_delivered();
            if is_bare && !self.turn.reported_compaction() {
                forget_usage(&mut self.start);
                let started_at = &self.start.provider_turn["startedAt"];
                events.push(self.turn.compaction_item(started_at));
            }
        }
        let mut events = self.turn.without_stored_nodes(events);
        let engine = self.providers.engine.clone();
        events.extend(agent_mode_changes(&engine, &self.session, &self.start.started).await);
        let (profile, root) = (self.live.instance.profile.clone(), self.root.clone());
        let model = look(move || work::executed_model(&profile, &root))
            .await
            .flatten();
        let tasks = if completed && !self.stopped {
            self.live.awaited_tasks(&self.turn)
        } else {
            Vec::new()
        };
        let thread = &mut self.start.turn_thread;
        thread["pendingBackgroundTasks"] = json!(tasks);
        let had_goal = !std::mem::take(&mut thread["goal"]).is_null();
        let stored = &mut self.start.started.provider_thread;
        if had_goal || !stored["goal"].is_null() {
            stored["goal"] = Value::Null;
        }
        if !tasks.is_empty() || !stored["pendingBackgroundTasks"].is_null() {
            stored["pendingBackgroundTasks"] = json!(tasks);
        }
        if broken {
            thread["status"] = json!("error");
            stored["status"] = json!("error");
        }
        let usage = self
            .usage
            .report(completed, self.turn.has_subagents(), model.as_deref());
        let ending = Ending {
            status,
            failure,
            events,
            model,
            usage,
            errored,
            gone,
            force_stopped: self.session.force_stopped.load(Ordering::SeqCst),
            settled_by_stop: self.settled_by_stop,
        };
        if !self.retire && !gone {
            let open = self.wire.iter().chain(&self.older);
            lock(&self.session.held_prompts).extend(open.filter_map(|wire| wire.id));
        }
        let (providers, session, live) = (self.providers, self.session, self.live);
        let id = str_field(&lock(&session.payload), "id")
            .unwrap_or_default()
            .to_owned();
        if self.retire {
            // The next turn must not find the agent this one leaves behind.
            providers.retire(&id, &session).await;
        }
        conclude(
            &providers,
            &session,
            &self.active,
            &mut self.inbound,
            self.writer,
            self.start,
            self.turn,
            ending,
        )
        .await;
        // The exit of an idle agent is written where its messages are read.
        let exited = live.has_exited() && !session.gone.swap(true, Ordering::SeqCst);
        if self.retire || gone || exited {
            let mut left = if self.retire {
                live.end_work("failed")
            } else {
                Vec::new()
            };
            left.insert(0, launch_phase(&session));
            if let Err(error) = engine.write(left, Vec::new()).await {
                eprintln!("provider: failed to record the agent's exit: {error}");
            }
            session.client.kill().await;
        } else {
            if completed && lock(&session.wake).calls_for_run() {
                session.offer_run(&providers);
            }
            live::read_trailing(&session, engine);
        }
    }
}
