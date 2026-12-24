//! A Codex run from its first native turn to its end. One run can take several native turns: Codex
//! goes on with a goal by itself, and T3 starts a new turn after the model was out of capacity
//! (`finalizeCodexTurn`, `retryTerminalFailure` and the goal holds in `CodexAdapterV2.ts`).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::acp::Inbound;
use super::codex::{
    ActiveTurn, CodexSession, ELICITATION, NativeTurn, SteerUpdate, elicitation, finish_root_turn,
    interrupt_lineage, late_messages, late_notification, leave_answer, native_turn_id,
    recorded_steer, release_after, sample_prompt_suggestion, seed_resumed_child,
    spawn_model_lookup, terminate_terminals,
};
use super::codex_adapter::{self, CodexTurn, Pending};
use super::codex_goals::CONTINUATION_GRACE;
use super::codex_session::asking_thread;
use super::codex_start::config_read;
use super::codex_subagents::{Parent, Tag};
use super::{
    Engine, Providers, Started, Writer, checkpoint_effects, finalize_with_reason, lock,
    read_settings, run_settled, str_field, superseded, superseded_events,
};
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

const STOP_WAIT: Duration = Duration::from_secs(10);

/// How a native turn ended.
#[derive(Clone)]
struct End {
    status: &'static str,
    at: String,
    error: Value,
    /// The app-server is gone, so nothing ended the turn's work.
    lost: bool,
}

impl End {
    fn now(status: &'static str) -> Self {
        Self {
            status,
            at: now_iso(),
            error: Value::Null,
            lost: false,
        }
    }

    fn lost() -> Self {
        Self {
            lost: true,
            ..Self::now("failed")
        }
    }
}

/// What the run waits for.
enum Phase {
    /// The native turn's end.
    Turn,
    /// A stopped turn ended before its subagents (`settleInterruptedLineage`).
    Lineage(End),
    /// A failed turn, until its work goes on in a new one.
    Retry(End),
    /// A goal's completed turn, until Codex starts the next. Its record waits too.
    Goal(End, Vec<Event>),
}

enum Step {
    Message(Option<Inbound>),
    Steer(SteerUpdate),
    Stop,
    /// A command settled the run without waiting for this turn.
    Settled,
    Phase,
    StalledRetry,
    Text,
    Plans,
}

pub(super) struct Run {
    pub providers: Arc<Providers>,
    pub session: Arc<CodexSession>,
    pub active: Arc<ActiveTurn>,
    pub inbound: mpsc::UnboundedReceiver<Inbound>,
    /// Messages that arrived before the turn, or while a Stop was on its way.
    pub backlog: VecDeque<Inbound>,
    pub interrupts: mpsc::UnboundedReceiver<()>,
    pub steer_updates: mpsc::UnboundedReceiver<SteerUpdate>,
    pub turn: CodexTurn,
    pub started: Started,
    pub native: String,
    pub suggest: bool,
    /// The `turn/start` request, for a turn that goes on with this one's work.
    pub request: Value,
    /// `/compact` runs as a turn of its own and is never retried.
    pub compacts: bool,
    /// Codex accepted the turn but has not started it (`nativeStartReady`).
    pub queued: bool,
}

struct Loop {
    engine: Arc<Engine>,
    writer: Writer,
    tag: Tag,
    root: Parent,
    phase: Phase,
    phase_at: Option<Instant>,
    text_at: Option<Instant>,
    plans_at: Option<Instant>,
    interrupting: bool,
    settled_by_stop: bool,
    /// The current native turn's end is written.
    finished: bool,
}

async fn at(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

impl Run {
    pub(super) async fn run(mut self) {
        let mut state = self.open().await;
        let stopped = super::settled_by_command(&state.engine, &self.started.run_id);
        tokio::pin!(stopped);
        let end = loop {
            let retry_at = matches!(state.phase, Phase::Turn)
                .then(|| self.turn.retry_deadline())
                .flatten();
            let step = if let Some(message) = self.backlog.pop_front() {
                Step::Message(Some(message))
            } else {
                tokio::select! {
                    biased;
                    Some(()) = self.interrupts.recv() => Step::Stop,
                    () = &mut stopped, if !state.settled_by_stop => Step::Settled,
                    () = at(state.text_at) => Step::Text,
                    () = at(state.plans_at) => Step::Plans,
                    Some(update) = self.steer_updates.recv() => Step::Steer(update),
                    message = self.inbound.recv() => Step::Message(message),
                    () = at(state.phase_at) => Step::Phase,
                    () = at(retry_at) => Step::StalledRetry,
                }
            };
            let end = match step {
                Step::Message(message) => self.on_message(&mut state, message).await,
                Step::Steer(update) => {
                    self.steer_status(&state, &update.message_id, update.status, false)
                        .await;
                    let _ = update.written.send(());
                    None
                }
                Step::Stop => self.stop(&mut state, true).await,
                Step::Settled => {
                    state.settled_by_stop = true;
                    if state.interrupting {
                        None
                    } else {
                        self.stop(&mut state, false).await
                    }
                }
                Step::Phase => {
                    state.phase_at = None;
                    self.on_phase_due(&mut state).await
                }
                Step::StalledRetry => Some(self.fail_stalled_retry(&state)),
                Step::Text => {
                    state.text_at = None;
                    let mut events = self.turn.flush_text();
                    events.extend(lock(&self.session.subagents).flush_text());
                    state.writer.emit(events);
                    None
                }
                Step::Plans => {
                    state.plans_at = None;
                    state.writer.emit(self.turn.flush_plans());
                    None
                }
            };
            if let Some(end) = end {
                break end;
            }
            if state.text_at.is_none()
                && (self.turn.has_dirty_text() || lock(&self.session.subagents).has_dirty_text())
            {
                state.text_at = Some(
                    Instant::now() + Duration::from_millis(codex_adapter::TEXT_FLUSH_INTERVAL_MS),
                );
            }
            if state.plans_at.is_none() && self.turn.has_dirty_plan() {
                state.plans_at = Some(
                    Instant::now() + Duration::from_millis(codex_adapter::PLAN_FLUSH_INTERVAL_MS),
                );
            }
        };
        self.settle(state, end).await;
    }

    async fn open(&mut self) -> Loop {
        let engine = self.providers.engine().clone();
        let writer = Writer::new(engine.clone(), self.started.streaming);
        // The opening turn ends its thread's startup phase.
        {
            let mut phase = lock(&self.session.phase);
            phase.open.insert(self.native.clone());
            phase.forget_starting(&self.native);
        }
        // Other attached threads see the shared session change in their own commits.
        let (opening, others): (Vec<Event>, Vec<Event>) = self
            .session
            .report_phase()
            .into_iter()
            .partition(|event| event.thread_id == self.started.thread_id);
        if !others.is_empty() {
            let engine = engine.clone();
            tokio::spawn(async move { super::codex::write_by_thread(&engine, others).await });
        }
        writer.emit(opening);
        let ctx = &self.turn.ctx;
        let thread_id = self.started.thread_id.clone();
        let app_thread = engine
            .read(move |connection| {
                Ok(crate::orchestration::mutations::load_thread(connection, &thread_id).ok())
            })
            .await
            .ok()
            .flatten()
            .unwrap_or(Value::Null);
        let mut state = Loop {
            engine,
            writer,
            tag: Tag {
                run_id: self.started.run_id.clone(),
                root_node_id: self.started.root_node_id.clone(),
                instance_id: ctx.instance_id.clone(),
            },
            root: Parent {
                thread_id: ctx.thread_id.clone(),
                run_id: Some(ctx.run_id.clone()),
                item_parent_node_id: ctx.root_node_id.clone(),
                root_node_id: ctx.root_node_id.clone(),
                provider_turn_id: ctx.provider_turn_id.clone(),
                provider_thread_id: ctx.provider_thread_id.clone(),
                provider_session_id: ctx.provider_session_id.clone(),
                native_thread_id: self.native.clone(),
                native_turn_id: ctx.native_turn_id.clone(),
                instance_id: ctx.instance_id.clone(),
                app_thread,
                model_selection: self.started.run["modelSelection"].clone(),
                subagent: None,
            },
            phase: Phase::Turn,
            phase_at: None,
            text_at: None,
            plans_at: None,
            interrupting: false,
            settled_by_stop: false,
            finished: false,
        };
        self.register(&mut state);
        state
    }

    /// `registerRootTurn`: the current native turn is the run's.
    fn register(&mut self, state: &mut Loop) {
        let ctx = &self.turn.ctx;
        state.root.provider_turn_id = ctx.provider_turn_id.clone();
        state.root.native_turn_id = ctx.native_turn_id.clone();
        state.finished = false;
        state.phase = Phase::Turn;
        state.phase_at = None;
        let session = &self.session;
        lock(&session.usage)
            .entry(self.native.clone())
            .or_default()
            .begin(&ctx.native_turn_id);
        lock(&session.limited).remove(&ctx.provider_thread_id);
        lock(&session.turns).insert(ctx.provider_turn_id.clone(), self.active.clone());
        lock(&session.subagents).set_root(state.root.clone());
        lock(&session.last_roots).insert(
            self.native.clone(),
            (state.root.clone(), state.tag.clone(), None),
        );
        self.active
            .native_turn
            .send_replace(NativeTurn::Running(ctx.native_turn_id.clone()));
        self.session.goals.begin_turn(&self.native);
        let mut events = vec![self.turn.started_event()];
        events.extend(self.goal_update());
        events.extend(self.mcp_notices(state));
        state.writer.emit(events);
    }

    /// The provider thread's goal, which its later records carry too.
    fn goal_update(&mut self) -> Vec<Event> {
        let events = self.session.goal_update(&self.native);
        self.keep_goal(events)
    }

    fn keep_goal(&mut self, events: Vec<Event>) -> Vec<Event> {
        if let Some(event) = events.last() {
            self.started.provider_thread["goal"] = event.payload["goal"].clone();
        }
        events
            .into_iter()
            .map(|event| self.started.tag(event))
            .collect()
    }

    fn mcp_notices(&mut self, state: &Loop) -> Vec<Event> {
        let settings = read_settings(&state.engine.config.settings_path());
        let thread = self.turn.ctx.thread_id.clone();
        let gateway = &self.providers.mcp.gateway;
        let needs = |server: &str| gateway.sign_in_required(&thread, server);
        self.providers.codex.mcp_notices(
            &self.session,
            &self.native,
            &settings,
            needs,
            &mut self.turn,
        )
    }

    async fn steer_status(&self, state: &Loop, message: &str, status: &str, at_start: bool) {
        state.writer.flush().await;
        let ctx = &self.turn.ctx;
        let update = super::steer_item_update(
            &state.engine,
            &ctx.thread_id,
            &ctx.run_id,
            message,
            status,
            at_start,
            "codex",
            &ctx.instance_id,
        );
        if let Some(event) = update.await {
            state.writer.emit(vec![event]);
        }
    }

    async fn on_message(&mut self, state: &mut Loop, message: Option<Inbound>) -> Option<End> {
        match message {
            Some(Inbound::Notification { method, params }) => {
                self.on_notification(state, &method, &params).await
            }
            Some(Inbound::Request { id, method, params }) => {
                self.on_request(state, id, &method, &params).await;
                None
            }
            Some(Inbound::Response { .. } | Inbound::CaughtUp(_)) => None,
            Some(Inbound::Exited) | None => Some(End::lost()),
        }
    }

    async fn on_notification(
        &mut self,
        state: &mut Loop,
        method: &str,
        params: &Value,
    ) -> Option<End> {
        if method == "item/commandExecution/outputDelta" {
            self.session
                .output_delta(&self.providers, params, Some(&self.turn.ctx.thread_id));
            return None;
        }
        if method == "mcpServer/startupStatus/updated" {
            let events = self.mcp_notices(state);
            state.writer.emit(events);
            return None;
        }
        if params["threadId"]
            .as_str()
            .is_some_and(|thread| thread != self.native)
        {
            let (events, unknown) = self.session.child_events(method, params, &state.tag);
            state.writer.emit(events);
            self.look_up_models(state, unknown);
            if let Phase::Lineage(end) = &state.phase
                && lock(&self.session.subagents)
                    .lineage_turns(&self.native)
                    .is_empty()
            {
                return Some(end.clone());
            }
            return None;
        }
        let turn_id = params["turn"]["id"].as_str();
        let ours = turn_id == Some(self.turn.ctx.native_turn_id.as_str());
        match method {
            "turn/started" => return self.on_turn_started(state, turn_id, params).await,
            "turn/completed" if ours => return self.on_turn_completed(state, params).await,
            "turn/completed" | "thread/closed" => {
                self.session.on_goal_message(method, params);
                return None;
            }
            "thread/goal/updated" | "thread/goal/cleared" => {
                let events = self.session.on_goal_message(method, params);
                let events = self.keep_goal(events);
                state.writer.emit(events);
                if matches!(state.phase, Phase::Goal(..)) && !self.session.goals.holds(&self.native)
                {
                    return self.release_goal(state);
                }
                return None;
            }
            // The goal of a turn that ended first is active now, or was not made active.
            super::codex::GOAL_STARTED => {
                let events = self.goal_update();
                state.writer.emit(events);
                if matches!(state.phase, Phase::Goal(..))
                    && !self.session.goals.is_active(&self.native)
                {
                    return self.release_goal(state);
                }
                return None;
            }
            _ => {}
        }
        // Work of a turn this run left behind, or never owned.
        if params["turnId"]
            .as_str()
            .is_some_and(|turn| turn != self.turn.ctx.native_turn_id)
        {
            late_notification(&self.providers, &self.session, method, params).await;
            return None;
        }
        seed_resumed_child(&state.engine, &self.session, &params["item"]).await;
        let (events, unknown) =
            self.session
                .subagent_items(&state.root, method, params, &state.tag);
        state.writer.emit(events);
        self.look_up_models(state, unknown);
        if let Some(client_id) = recorded_steer(method, params)
            && lock(&self.active.steers).remove(client_id)
        {
            self.steer_status(state, client_id, "completed", true).await;
        }
        let events = self.turn.on_notification(method, params);
        state.writer.emit(events);
        None
    }

    fn look_up_models(&self, state: &Loop, children: Vec<String>) {
        for native in children {
            spawn_model_lookup(&state.engine, &self.session, native, state.tag.clone());
        }
    }

    async fn on_turn_started(
        &mut self,
        state: &mut Loop,
        turn_id: Option<&str>,
        params: &Value,
    ) -> Option<End> {
        let turn_id = turn_id?;
        if turn_id == self.turn.ctx.native_turn_id {
            if std::mem::take(&mut self.queued) && state.interrupting {
                state.phase_at = None;
                return self.interrupt_turn(state).await;
            }
            return None;
        }
        if matches!(state.phase, Phase::Goal(..)) {
            let started_at = codex_adapter::codex_timestamp(params["turn"]["startedAt"].as_i64());
            self.adopt(state, turn_id, started_at);
            return None;
        }
        let events = self
            .session
            .stop_orphan(&self.native, turn_id, state.interrupting)
            .await;
        let events = self.keep_goal(events);
        state.writer.emit(events);
        None
    }

    /// Codex went on with the goal: its next turn belongs to this run.
    fn adopt(&mut self, state: &mut Loop, turn_id: &str, started_at: String) {
        if let Phase::Goal(_, held) = std::mem::replace(&mut state.phase, Phase::Turn) {
            state.writer.emit(held);
        }
        let next = CodexTurn::new(self.next_context(turn_id));
        self.replace_turn(state, next, started_at);
    }

    fn next_context(&self, turn_id: &str) -> codex_adapter::CodexContext {
        let mut ctx = self.turn.ctx.clone();
        ctx.native_turn_id = turn_id.to_owned();
        ctx.provider_turn_id = codex_adapter::provider_turn_id(turn_id);
        ctx.provider_turn_ordinal += 1;
        ctx
    }

    fn replace_turn(&mut self, state: &mut Loop, mut next: CodexTurn, started_at: String) {
        next.turn_started_at = started_at;
        next.interrupted = state.interrupting;
        let previous = std::mem::replace(&mut self.turn, next);
        self.session
            .retain_background(&state.engine, &self.native, previous);
        self.register(state);
    }

    async fn on_turn_completed(&mut self, state: &mut Loop, params: &Value) -> Option<End> {
        if state.finished {
            return None;
        }
        let native = &params["turn"];
        self.turn.note_end(native);
        let status = match native["status"].as_str() {
            Some("completed") if state.interrupting => "interrupted",
            Some("completed") => "completed",
            Some("interrupted") => "interrupted",
            _ => "failed",
        };
        let end = End {
            status,
            at: codex_adapter::codex_timestamp(native["completedAt"].as_i64()),
            error: native["error"].clone(),
            lost: false,
        };
        if status == "failed"
            && !self.compacts
            && !state.interrupting
            && let Some((delay, row)) = self.turn.retry_failed_turn(&end.error)
        {
            self.active.native_turn.send_replace(NativeTurn::Waiting);
            state.writer.emit(vec![row]);
            state.phase = Phase::Retry(end);
            state.phase_at = Some(Instant::now() + delay);
            return None;
        }
        if state.interrupting
            && !lock(&self.session.subagents)
                .lineage_turns(&self.native)
                .is_empty()
        {
            // The root's provider turn ends now; its run waits for the lineage.
            let events = self.finish_turn(state, &end);
            state.writer.emit(events);
            state.phase = Phase::Lineage(end);
            state.phase_at = Some(Instant::now() + STOP_WAIT);
            return None;
        }
        if status == "completed" && self.session.goals.holds(&self.native) {
            return self.hold_for_goal(state, end).await;
        }
        Some(end)
    }

    fn finish_turn(&mut self, state: &mut Loop, end: &End) -> Vec<Event> {
        state.finished = true;
        finish_root_turn(
            &self.session,
            &mut self.turn,
            &self.native,
            end.status,
            &end.at,
        )
    }

    /// Codex goes on with an active goal at once, so the run waits for its next turn. One that a
    /// delegated task will wake pauses instead: a turn could only say that the task still runs.
    async fn hold_for_goal(&mut self, state: &mut Loop, end: End) -> Option<End> {
        self.active.native_turn.send_replace(NativeTurn::Waiting);
        let mut events = self.finish_turn(state, &end);
        let held = events
            .iter()
            .position(|event| event.kind == "provider-turn.updated")
            .map(|index| events.remove(index));
        state.writer.emit(events);
        state.phase = Phase::Goal(end, held.into_iter().collect());
        if self.session.goals.is_active(&self.native)
            && super::task_will_wake(&state.engine, &self.started.thread_id).await
        {
            return self.pause_goal(state, true).await;
        }
        state.phase_at = Some(Instant::now() + CONTINUATION_GRACE);
        None
    }

    /// A goal must not read as active once its run ends.
    async fn pause_goal(&mut self, state: &mut Loop, waits_for_wake: bool) -> Option<End> {
        let events = self.session.pause_goal(&self.native, waits_for_wake).await;
        let events = self.keep_goal(events);
        state.writer.emit(events);
        self.release_goal(state)
    }

    fn release_goal(&mut self, state: &mut Loop) -> Option<End> {
        let Phase::Goal(end, held) = std::mem::replace(&mut state.phase, Phase::Turn) else {
            return None;
        };
        state.writer.emit(held);
        Some(end)
    }

    async fn on_phase_due(&mut self, state: &mut Loop) -> Option<End> {
        match std::mem::replace(&mut state.phase, Phase::Turn) {
            // Codex neither started nor ended the stopped turn.
            Phase::Turn => {
                eprintln!("codex: the stopped turn did not end");
                Some(End::now("interrupted"))
            }
            Phase::Lineage(end) => Some(end),
            Phase::Retry(end) => self.retry(state, end).await,
            Phase::Goal(end, held) => {
                state.phase = Phase::Goal(end, held);
                if self.session.goals.is_active(&self.native) {
                    eprintln!("codex: the goal's next turn did not start; pausing it");
                    return self.pause_goal(state, false).await;
                }
                self.release_goal(state)
            }
        }
    }

    /// `retryTerminalFailure`: the persisted history goes on with empty input, so the message is
    /// not sent again.
    async fn retry(&mut self, state: &mut Loop, end: End) -> Option<End> {
        let retry = self.turn.detach_retry();
        self.turn.continues = true;
        let events = self.finish_turn(state, &end);
        state.writer.emit(events);
        let client = self.session.client();
        let config = config_read(&client, &self.request["cwd"]).await;
        let mut request = self.request.clone();
        request["input"] = json!([]);
        if let Some(summary) = config["model_reasoning_summary"].as_str() {
            request["summary"] = json!(summary);
        }
        // A speed changed during the failed attempt outlives the retry.
        if let Some(tier) = lock(&self.active.tier).clone() {
            request["serviceTier"] = json!(tier);
        }
        let answer = client.request("turn/start", request);
        let started = match tokio::time::timeout(Duration::from_secs(120), answer).await {
            Ok(Ok(started)) => started,
            answer => {
                eprintln!("codex: the turn's retry did not start: {:?}", answer.err());
                let events = self.turn.fail_retry(retry);
                state.writer.emit(events);
                return Some(end);
            }
        };
        let Some(turn_id) = native_turn_id(&started) else {
            let events = self.turn.fail_retry(retry);
            state.writer.emit(events);
            return Some(end);
        };
        self.queued = started["turn"]["startedAt"].is_null();
        let ctx = self.next_context(turn_id);
        let next = self.turn.retry_as(ctx, retry);
        let started_at = codex_adapter::codex_timestamp(started["turn"]["startedAt"].as_i64());
        self.replace_turn(state, next, started_at);
        None
    }

    /// `watchProviderRetry`: the next prompt waits for the turn Codex still runs.
    fn fail_stalled_retry(&mut self, state: &Loop) -> End {
        self.turn.fail_stalled_retry();
        let turn_id = self.turn.ctx.native_turn_id.clone();
        self.session
            .goals
            .set_orphan(&self.native, &turn_id, self.queued);
        if !self.queued && !state.interrupting {
            let client = self.session.client();
            let request = json!({"threadId": self.native, "turnId": turn_id});
            tokio::spawn(async move {
                let stopped = client.request("turn/interrupt", request);
                if !matches!(tokio::time::timeout(STOP_WAIT, stopped).await, Ok(Ok(_))) {
                    eprintln!("codex: the stalled turn was not stopped");
                }
            });
        }
        End::now("failed")
    }

    /// `interruptTurn`. `asked` cancels what the turn still asks; a command that settled the run
    /// cancelled that itself.
    async fn stop(&mut self, state: &mut Loop, asked: bool) -> Option<End> {
        state.interrupting = true;
        self.turn.interrupted = true;
        self.session.stop_goal(&self.native).await;
        if matches!(state.phase, Phase::Goal(..)) {
            // Codex can go on with the goal while the pause is on its way.
            while let Ok(message) = self.inbound.try_recv() {
                self.backlog.push_back(message);
            }
            let next = self.backlog.iter().position(|message| {
                matches!(message, Inbound::Notification { method, params }
                    if method == "turn/started" && params["threadId"] == self.native.as_str())
            });
            let Some(Inbound::Notification { params, .. }) =
                next.and_then(|index| self.backlog.remove(index))
            else {
                self.release_goal(state);
                return Some(End::now("interrupted"));
            };
            let turn_id = params["turn"]["id"].as_str().unwrap_or_default().to_owned();
            self.adopt(
                state,
                &turn_id,
                codex_adapter::codex_timestamp(params["turn"]["startedAt"].as_i64()),
            );
        }
        if matches!(state.phase, Phase::Retry(_)) {
            return Some(End::now("interrupted"));
        }
        // Codex cannot stop a turn it has not started.
        if self.queued {
            state.phase_at = Some(Instant::now() + STOP_WAIT);
            return None;
        }
        let end = self.interrupt_turn(state).await;
        if asked {
            let pending: Vec<Pending> = lock(&self.active.pending)
                .drain()
                .map(|(_, pending)| pending)
                .collect();
            // Codex drops what a stopped turn still asks, so no answer goes to it.
            for request in pending {
                let result = codex_adapter::cancelled_result(&request);
                leave_answer(&self.providers.mcp.approvals, &request, &result);
                state.writer.emit(self.turn.cancel_events(&request));
            }
        }
        end
    }

    async fn interrupt_turn(&mut self, state: &mut Loop) -> Option<End> {
        let request = json!({"threadId": self.native, "turnId": self.turn.ctx.native_turn_id});
        let stopped = self
            .session
            .client()
            .request("turn/interrupt", request)
            .await;
        interrupt_lineage(&self.session, &self.native).await;
        terminate_terminals(&self.session, &self.native, self.turn.terminals());
        // Codex refuses to stop a turn that has ended, so its end may never come.
        if stopped.is_err() {
            state.phase_at = Some(Instant::now());
        }
        None
    }

    async fn on_request(&mut self, state: &Loop, id: Value, method: &str, params: &Value) {
        let client = self.session.client();
        let turn_id = params["turnId"].as_str();
        let subagent_node =
            turn_id.and_then(|turn| lock(&self.session.subagents).approval_subagent_node(turn));
        // Older app-servers name the conversation instead of the turn.
        let ours = turn_id == Some(self.turn.ctx.native_turn_id.as_str())
            || subagent_node.is_some()
            || params["conversationId"] == self.native.as_str()
            || method == ELICITATION
                && turn_id.is_none()
                && params["threadId"] == self.native.as_str();
        let node = subagent_node.as_deref();
        let asked = if method == ELICITATION {
            let approvals = &self.providers.mcp.approvals;
            if ours {
                elicitation(
                    approvals,
                    &mut self.turn,
                    &state.root.app_thread,
                    &id,
                    params,
                    node,
                )
            } else {
                Err(json!({"action": "cancel"}))
            }
        } else if !ours {
            let _ = client
                .respond_error(id, -32601, "T3 Code does not handle this request.")
                .await;
            return;
        } else if let Some(answer) =
            self.session
                .standing_answer(&self.active.runtime_mode, method, params)
        {
            Err(answer)
        } else if let Some(card) = self.turn.on_request(id.clone(), method, params, node) {
            Ok(card)
        } else {
            let _ = client
                .respond_error(id, -32601, "T3 Code does not handle this request.")
                .await;
            return;
        };
        match asked {
            Ok((mut pending, events)) => {
                pending.asked_in = asking_thread(params)
                    .map(|thread| (thread.to_owned(), self.active.runtime_mode.clone()));
                let request_id = str_field(&pending.request, "id")
                    .unwrap_or_default()
                    .to_owned();
                lock(&self.active.pending).insert(request_id, pending);
                state.writer.emit(events);
            }
            Err(answer) => {
                let _ = client.respond(id, answer).await;
            }
        }
    }

    /// `makeRootTerminalEvent` and `publishRootTerminal` for a failed turn.
    async fn failure(&mut self, end: &End) -> Event {
        let session = self.session.clone();
        let limits = lock(&session.limits).clone();
        let mut failure = self
            .turn
            .terminal_failure(&end.error, &end.at, &limits, &session.zone);
        let limited = failure["class"] == "usage_limit";
        if limited
            && failure["resetAt"].is_null()
            && !super::codex_failure::is_sharing_cap(&failure)
        {
            session.read_limits(&limits).await;
            failure["resetAt"] = json!(super::codex_failure::reset_at(
                &failure,
                &lock(&session.limits)
            ));
        }
        let row = self.turn.failure_item(&failure);
        if limited {
            let (status, id) = (
                self.providers.status.clone(),
                self.turn.ctx.instance_id.clone(),
            );
            tokio::spawn(async move { status.refresh_usage(&id).await });
            lock(&session.limited).insert(self.turn.ctx.provider_thread_id.clone(), row.clone());
        }
        row
    }

    async fn settle(mut self, mut state: Loop, end: End) {
        let session = self.session.clone();
        let native_turn = self.turn.ctx.native_turn_id.clone();
        lock(&session.turns).retain(|_, active| !Arc::ptr_eq(active, &self.active));
        self.active.native_turn.send_replace(NativeTurn::Ended);
        lock(&session.subagents).clear_root(&self.native, &native_turn);
        lock(&session.phase).open.remove(&self.native);
        let pending: Vec<Pending> = lock(&self.active.pending)
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        let mut events = Vec::new();
        // The release of a dead session expires its requests.
        if !end.lost {
            for request in pending {
                events.extend(self.turn.cancel_events(&request));
            }
        }
        if !state.finished && !end.lost {
            events.extend(self.finish_turn(&mut state, &end));
        }
        let Loop {
            engine,
            writer,
            settled_by_stop,
            ..
        } = state;
        if superseded(&engine, &self.started).await {
            writer.finish(superseded_events(events), Vec::new()).await;
        } else if settled_by_stop || run_settled(&engine, &self.started.run_id).await {
            // The command that stopped the run already settled it and captured its checkpoint.
            writer.finish(events, Vec::new()).await;
        } else if end.lost {
            writer.emit(events);
            writer.flush().await;
            let message = super::codex::exit_message(&session.client()).await;
            let settled = super::lost_terminal(&engine, &self.started, &message).await;
            writer
                .finish(settled, checkpoint_effects(&self.started))
                .await;
        } else {
            writer.emit(std::mem::take(&mut events));
            let row = if end.status == "failed" {
                Some(self.failure(&end).await)
            } else if end.status == "completed" {
                self.stop_reason()
            } else {
                None
            };
            let failed = end.status == "failed";
            if failed {
                events.extend(row.clone());
            }
            let reason = self.turn.outcome.hook_stop.take();
            let mut settled =
                finalize_with_reason(&engine, &self.started, end.status, events, reason).await;
            if let Some(row) = row.filter(|_| !failed) {
                let attempt = settled
                    .iter()
                    .position(|event| event.kind == "run-attempt.updated");
                settled.insert(attempt.map_or(0, |index| index + 1), row);
            }
            if let Some(thread) = settled.last() {
                session
                    .goals
                    .remember(&self.native, &self.started.thread_id, &thread.payload);
            }
            writer
                .finish(settled, checkpoint_effects(&self.started))
                .await;
        }
        if let Some(last) = lock(&session.last_roots).get_mut(&self.native) {
            last.2 = Some(end.status);
        }
        let turn_ctx = self.turn.ctx.clone();
        if end.status == "completed" {
            session.retain_background(&engine, &self.native, self.turn);
        }
        late_messages(
            &self.providers,
            &session,
            &mut self.backlog,
            &mut self.inbound,
        )
        .await;
        if end.status == "completed" && self.suggest {
            let client = session.client();
            sample_prompt_suggestion(
                &self.providers,
                &client,
                &self.started,
                &self.native,
                &turn_ctx,
            )
            .await;
        }
        // A turn that ended with the app-server gone leaves no route behind.
        if end.status == "failed" && lock(&session.routes).get(&self.native).is_none() {
            lock(&session.loaded).remove(&self.native);
        }
        release_after(self.providers, session, self.started, self.native);
    }

    /// Codex reports a turn a hook stopped as completed; its reason stays visible.
    fn stop_reason(&mut self) -> Option<Event> {
        let reason = self.turn.outcome.hook_stop.take()?;
        let now = now_iso();
        let started = &self.started;
        let ordinal = started.run["ordinal"].as_i64().unwrap_or(1) * 100 + 98;
        Some(started.tag(Event::new(
            &started.thread_id,
            "turn-item.updated",
            &now,
            json!({
                "id": ids::run_signal_item(&started.run_id, "provider-stop-reason"),
                "threadId": started.thread_id,
                "runId": started.run_id,
                "nodeId": started.root_node_id,
                "providerThreadId": started.provider_thread_id,
                "providerTurnId": started.root["providerTurnId"],
                "nativeItemRef": null,
                "parentItemId": null,
                "ordinal": ordinal,
                "status": "completed",
                "title": "Stopped by the provider",
                "startedAt": now,
                "completedAt": now,
                "updatedAt": now,
                "type": "system_notice",
                "level": "warning",
                "message": reason,
            }),
        )))
    }
}
