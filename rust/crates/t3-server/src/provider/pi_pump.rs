//! A Pi session's one task: it owns what Pi sends from the day the process opens until it exits,
//! the turn that runs, and the work Pi starts on its own between turns (`handleSessionEvent` and
//! the event pump of `packages/provider-pi/src/server/adapter.ts`).

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::pi::{PROCESS_EXITED, PiSession, REQUEST_TIMEOUT, SHORT_TIMEOUT, schedule_idle_stop};
use super::pi_adapter::{self, DRIVER, PiTurn, TreeRefs, native_ref};
use super::pi_compaction;
use super::pi_dialogs::{Dialog, Dialogs, Opened, Owner, Place, Refused};
use super::pi_subagents::AsyncRuns;
use super::{
    Providers, Started, Writer, checkpoint_effects, continuations, failure, finalize, lock,
    run_settled, settled_by_command, steer_item_update,
};
use crate::orchestration::sink::Event;
use crate::orchestration::{rollback, str_field};
use crate::time::now_iso;

const SETTLE_PROBE_MAX_ATTEMPTS: u32 = 3;
const SETTLE_PROBE_RETRY_DELAY: Duration = Duration::from_millis(100);
const KILL_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Pi refuses every prompt while it compacts.
const COMPACTING_REJECTION: &str = "Cannot submit a prompt while compaction is in progress";

pub(super) type Reply<T> = oneshot::Sender<Result<T, String>>;

/// What the rest of the server asks of a session.
pub(super) enum Control {
    Start(Box<Install>, Reply<()>),
    Steer {
        turn_id: String,
        message_id: String,
        input: Input,
        reply: Reply<()>,
    },
    /// Answers whether something is being stopped.
    Stop {
        turn_id: String,
        reply: oneshot::Sender<bool>,
    },
    Respond {
        request_id: String,
        decision: Option<String>,
        answers: Option<Map<String, Value>>,
        reply: Reply<()>,
    },
    /// Nobody takes the run Pi's own work asked for.
    RefuseWake,
    /// Whether that work still waits for its run.
    WakeWaits(oneshot::Sender<bool>),
    Rewind(Reply<()>),
    /// The rewind is over; `moved` when Pi holds another file now.
    Rewound {
        moved: bool,
        reply: oneshot::Sender<Vec<Event>>,
    },
}

/// What starts or steers a turn.
pub(super) enum Input {
    Prompt(Value),
    Compact(Value),
    /// The turn takes over what Pi already started.
    Wake,
}

/// A turn ready to run.
pub(super) struct Install {
    pub turn: PiTurn,
    pub started: Started,
    pub input: Input,
    /// Written once Pi has the prompt.
    pub opening: Vec<Event>,
    pub generation: u64,
}

struct Live {
    turn: PiTurn,
    started: Started,
    writer: Writer,
    generation: u64,
    settled_by_command: Pin<Box<dyn Future<Output = ()> + Send + Sync>>,
    settled: bool,
    /// Refs captured before Stop ended Pi (`stopTreeRefs`).
    stop_refs: Option<Option<TreeRefs>>,
    /// The user's prompt joined work Pi had already started.
    adopted_wake: bool,
    /// Why Pi refused that prompt; the work it joined goes on.
    rejected_prompt: Option<Value>,
    /// Activity since a probe was sent makes its answer stale.
    probe_generation: u64,
}

/// A turn that ended, before its run settles.
struct Ending {
    live: Live,
    status: &'static str,
    terminal: Vec<Event>,
}

/// A prompt Pi has not answered yet.
struct Prompt {
    id: String,
    turn_id: String,
    /// The steered message; `None` for the prompt that started the turn.
    steer: Option<String>,
    record: Value,
}

struct Compact {
    turn_id: String,
    steer: bool,
}

struct Probe {
    turn_id: String,
    generation: u64,
    after_activity: bool,
    attempt: u32,
    /// `None` when Pi did not answer.
    state: Option<Value>,
}

/// Answers to requests the pump did not wait for.
enum Answer {
    Probe(Probe),
    QueueCleared { turn_id: String, texts: Vec<String> },
    Aborted { turn_id: String },
}

enum Next {
    Control(Control),
    SettledByCommand,
    Due,
    Record(Option<Value>),
    Answer(Answer),
}

pub(super) struct Pump {
    providers: Arc<Providers>,
    session: Arc<PiSession>,
    inbound: mpsc::UnboundedReceiver<Value>,
    controls: mpsc::UnboundedReceiver<Control>,
    answers: (
        mpsc::UnboundedSender<Answer>,
        mpsc::UnboundedReceiver<Answer>,
    ),
    current: Option<Live>,
    /// Turns that ended: the last one, for the notices extensions show after it, and those whose
    /// calls or subagents still run.
    ended: Vec<PiTurn>,
    last_ended: Option<String>,
    /// A turn waiting for Pi to answer the prompts before it.
    parked: Option<(Box<Install>, Reply<()>)>,
    /// What Pi did on its own since it started without a prompt, until a turn takes it.
    wake: Option<Vec<Value>>,
    dialogs: Dialogs,
    prompts: VecDeque<Prompt>,
    next_prompt: u64,
    compacts: VecDeque<Compact>,
    /// Pi compacts, with or without a turn.
    compacting: bool,
    held: Vec<Prompt>,
    /// Prompts Pi refused because it had just begun to compact; they come before the held ones.
    rejected_held: usize,
    /// The turn whose held prompt was just sent: its answer arms the next probe.
    released: Option<String>,
    /// Calls in flight, by the turn that started them.
    open_tools: HashMap<String, String>,
    runs: AsyncRuns,
    /// Extension errors reported between turns, shown on the next.
    extension_errors: Vec<Value>,
    /// Statuses the extensions announce while a rewind moves Pi to another file.
    rewinding: Option<Vec<Value>>,
}

async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl Pump {
    pub fn new(
        providers: Arc<Providers>,
        session: Arc<PiSession>,
        inbound: mpsc::UnboundedReceiver<Value>,
        controls: mpsc::UnboundedReceiver<Control>,
    ) -> Self {
        Self {
            providers,
            session,
            inbound,
            controls,
            answers: mpsc::unbounded_channel(),
            current: None,
            ended: Vec::new(),
            last_ended: None,
            parked: None,
            wake: None,
            dialogs: Dialogs::default(),
            prompts: VecDeque::new(),
            next_prompt: 0,
            compacts: VecDeque::new(),
            compacting: false,
            held: Vec::new(),
            rejected_held: 0,
            released: None,
            open_tools: HashMap::new(),
            runs: AsyncRuns::default(),
            extension_errors: Vec::new(),
            rewinding: None,
        }
    }

    pub async fn run(mut self) {
        loop {
            self.session
                .working
                .store(self.has_pending_work(), Ordering::SeqCst);
            let due = [
                self.current
                    .as_ref()
                    .and_then(|live| live.turn.next_flush()),
                self.dialogs.next_expiry(),
                self.runs.next_release(),
            ]
            .into_iter()
            .flatten()
            .min();
            let current = &mut self.current;
            let settled = async {
                match current {
                    Some(live) if !live.settled => live.settled_by_command.as_mut().await,
                    _ => std::future::pending().await,
                }
            };
            let next = tokio::select! {
                biased;
                Some(control) = self.controls.recv() => Next::Control(control),
                () = settled => Next::SettledByCommand,
                () = wait_until(due) => Next::Due,
                record = self.inbound.recv() => Next::Record(record),
                // Behind the records Pi sent before it answered.
                Some(answer) = self.answers.1.recv() => Next::Answer(answer),
            };
            match next {
                Next::Control(control) => self.control(control).await,
                Next::SettledByCommand => {
                    if let Some(live) = &mut self.current {
                        live.settled = true;
                    }
                    self.stop(None).await;
                }
                Next::Due => self.due().await,
                Next::Record(Some(record)) => self.observe(record).await,
                Next::Record(None) => break,
                Next::Answer(answer) => self.answer(answer).await,
            }
        }
        self.exited().await;
    }

    /// `hasPendingBackgroundWork`, or a turn: Pi must not be stopped for idleness.
    fn has_pending_work(&self) -> bool {
        self.current.is_some()
            || self.wake.is_some()
            || !self.runs.is_idle()
            || !self.open_tools.is_empty()
    }

    fn current_id(&self) -> Option<&str> {
        self.current
            .as_ref()
            .map(|live| live.turn.provider_turn_id())
    }

    fn stopping(&self) -> bool {
        self.session.stop_requested.load(Ordering::SeqCst)
    }

    async fn write(&self, events: Vec<Event>) {
        if events.is_empty() {
            return;
        }
        if let Err(error) = self.providers.engine().write(events, Vec::new()).await {
            eprintln!("pi: failed to record what Pi reported: {error}");
        }
    }

    /// Behind what the running turn wrote, or at once between turns.
    async fn emit(&self, events: Vec<Event>) {
        match &self.current {
            Some(live) => live.writer.emit(events),
            None => self.write(events).await,
        }
    }

    async fn control(&mut self, control: Control) {
        match control {
            Control::Start(install, reply) => {
                // What Pi sent before this belongs to no turn.
                while let Ok(record) = self.inbound.try_recv() {
                    self.observe(record).await;
                }
                if self.prompts.is_empty() {
                    let _ = reply.send(self.install(*install).await);
                } else {
                    self.parked = Some((install, reply));
                }
            }
            Control::Steer {
                turn_id,
                message_id,
                input,
                reply,
            } => {
                let _ = reply.send(self.steer(turn_id, message_id, input).await);
            }
            Control::Stop { turn_id, reply } => {
                self.stop(Some(&turn_id)).await;
                let _ = reply.send(self.stopping());
            }
            Control::Respond {
                request_id,
                decision,
                answers,
                reply,
            } => {
                let answered = self
                    .respond(&request_id, decision.as_deref(), answers.as_ref())
                    .await;
                let _ = reply.send(answered);
            }
            Control::RefuseWake => self.stop_wake().await,
            Control::WakeWaits(reply) => {
                let _ = reply.send(self.wake.is_some() && !self.stopping());
            }
            Control::Rewind(reply) => {
                let refusal = if self.current.is_some() {
                    Some("Cannot roll back while a Pi turn is active")
                } else if self.wake.is_some() {
                    Some("Cannot roll back while native Pi work awaits a turn")
                } else if self.stopping() {
                    Some("Pi rollback ownership changed before its fork could start")
                } else {
                    None
                };
                if refusal.is_none() {
                    self.rewinding = Some(Vec::new());
                }
                let _ = reply.send(refusal.map_or(Ok(()), |text| Err(text.to_owned())));
            }
            Control::Rewound { moved, reply } => {
                while let Ok(record) = self.inbound.try_recv() {
                    self.observe(record).await;
                }
                let statuses = self.rewinding.take().unwrap_or_default();
                let events = if moved {
                    self.last_ended = None;
                    self.session.replace_statuses(&statuses)
                } else {
                    statuses
                        .iter()
                        .filter_map(|record| self.session.extension_status(record))
                        .collect()
                };
                let _ = reply.send(events);
            }
        }
    }

    /// `startTurn` from the point where the turn is installed.
    async fn install(&mut self, install: Install) -> Result<(), String> {
        if self.stopping() {
            return Err("Cannot start a Pi turn after session closure".into());
        }
        let Install {
            turn,
            started,
            input,
            opening,
            generation,
        } = install;
        let wake = self.wake.take();
        self.runs.release_all();
        let continuation = matches!(input, Input::Wake);
        let turn_id = turn.provider_turn_id().to_owned();
        self.send_input(input, &turn_id, None).await?;
        let engine = self.providers.engine();
        engine
            .write(opening, Vec::new())
            .await
            .map_err(|error| error.to_string())?;
        let started_run = started.run_id.clone();
        self.current = Some(Live {
            writer: Writer::new(engine.clone(), &started),
            settled_by_command: Box::pin(settled_by_command(engine, &started_run)),
            settled: false,
            stop_refs: None,
            adopted_wake: wake.is_some() && !continuation,
            rejected_prompt: None,
            probe_generation: 0,
            turn,
            started,
            generation,
        });
        match wake {
            Some(records) => {
                for record in records {
                    if !continuation && record["type"] == "agent_settled" {
                        if let Some(live) = &mut self.current {
                            live.turn.native_aborted = record["aborted"] == true;
                            live.turn.settle_when_idle = true;
                        }
                        continue;
                    }
                    Box::pin(self.handle(record)).await;
                }
            }
            None if continuation => self.settle().await,
            None => {}
        }
        for record in std::mem::take(&mut self.extension_errors) {
            Box::pin(self.handle(record)).await;
        }
        Ok(())
    }

    async fn send_input(
        &mut self,
        input: Input,
        turn_id: &str,
        steer: Option<String>,
    ) -> Result<(), String> {
        match input {
            Input::Prompt(record) => {
                self.send_prompt(Prompt {
                    id: String::new(),
                    turn_id: turn_id.to_owned(),
                    steer,
                    record,
                })
                .await
            }
            Input::Compact(record) => {
                self.session.client.send(&record).await?;
                self.compacts.push_back(Compact {
                    turn_id: turn_id.to_owned(),
                    steer: steer.is_some(),
                });
                Ok(())
            }
            Input::Wake => Ok(()),
        }
    }

    async fn send_prompt(&mut self, mut prompt: Prompt) -> Result<(), String> {
        if self.compacting {
            self.held.push(prompt);
            return Ok(());
        }
        prompt.id = format!("t3-prompt-{}", self.next_prompt);
        self.next_prompt += 1;
        prompt.record["id"] = json!(prompt.id);
        self.session.client.send(&prompt.record).await?;
        self.prompts.push_back(prompt);
        Ok(())
    }

    /// `steerTurn`: a prompt queues into the running turn; `/compact` runs Pi's compaction.
    async fn steer(
        &mut self,
        turn_id: String,
        message_id: String,
        input: Input,
    ) -> Result<(), String> {
        if self.current_id() != Some(&turn_id) {
            return Err(format!("Pi turn {turn_id} is not active"));
        }
        self.send_input(input, &turn_id, Some(message_id)).await?;
        if let Some(live) = &mut self.current {
            live.probe_generation += 1;
        }
        Ok(())
    }

    async fn respond(
        &mut self,
        request_id: &str,
        decision: Option<&str>,
        answers: Option<&Map<String, Value>>,
    ) -> Result<(), String> {
        match self.dialogs.answer(request_id, decision, answers) {
            Ok(response) => {
                self.session.client.send(&response).await?;
                let events = self.dialogs.answered(request_id, decision);
                self.emit(events).await;
                Ok(())
            }
            Err(Refused::Gone(message)) => Err(message),
            Err(Refused::Expired(dialog, message)) => {
                self.cancel_dialogs(vec![*dialog]).await;
                Err(message)
            }
        }
    }

    /// `cancelPrompt` for each.
    async fn cancel_dialogs(&mut self, dialogs: Vec<Dialog>) {
        for dialog in dialogs {
            let (response, events) = dialog.cancel();
            let _ = self.session.client.send(&response).await;
            self.emit(events).await;
        }
    }

    async fn due(&mut self) {
        if let Some(live) = &mut self.current {
            let flushed = live.turn.flush_due();
            live.writer.emit(flushed);
        }
        let expired = self.dialogs.take_expired();
        self.cancel_dialogs(expired).await;
        self.runs.release_due();
    }

    /// Stop always ends Pi (`requestRuntimeRestart`): the turn's queue is cleared and its run
    /// aborted first, while the pump goes on with what Pi reports.
    async fn stop(&mut self, turn_id: Option<&str>) {
        let Some(live) = &mut self.current else {
            return self.stop_wake().await;
        };
        if turn_id.is_some_and(|id| id != live.turn.provider_turn_id()) || live.turn.interrupted {
            return;
        }
        live.turn.interrupted = true;
        self.session.stop_requested.store(true, Ordering::SeqCst);
        let turn_id = live.turn.provider_turn_id().to_owned();
        if live.turn.settle_when_idle {
            return self.end_stopped(&turn_id).await;
        }
        let (session, answers) = (self.session.clone(), self.answers.0.clone());
        tokio::spawn(async move {
            // Abort leaves queued steers for the next prompt.
            let cleared = session
                .request(json!({"type": "clear_queue"}), SHORT_TIMEOUT)
                .await
                .unwrap_or(Value::Null);
            let texts = ["steering", "followUp"]
                .iter()
                .filter_map(|key| cleared[*key].as_array())
                .flatten()
                .filter_map(|text| text.as_str().map(str::to_owned))
                .collect();
            let _ = answers.send(Answer::QueueCleared {
                turn_id: turn_id.clone(),
                texts,
            });
            let _ = session
                .request(json!({"type": "abort"}), SHORT_TIMEOUT)
                .await;
            let _ = answers.send(Answer::Aborted { turn_id });
        });
    }

    /// Reads where Pi's session stands while it can still answer, then ends the process.
    async fn end_stopped(&mut self, turn_id: &str) {
        if let Some(live) = &mut self.current
            && live.turn.provider_turn_id() == turn_id
            && live.stop_refs.is_none()
        {
            live.probe_generation += 1;
            if let Ok(state) = self
                .session
                .request(json!({"type": "get_state"}), SHORT_TIMEOUT)
                .await
            {
                self.session.adopt_session_file(&state);
            }
            live.stop_refs = Some(self.session.capture_tree_refs(SHORT_TIMEOUT).await);
        }
        self.session.client.terminate().await;
    }

    /// `stopPendingWake`.
    async fn stop_wake(&mut self) {
        if self.wake.take().is_none() {
            return;
        }
        self.session.stop_requested.store(true, Ordering::SeqCst);
        let open = self.dialogs.take_all();
        self.cancel_dialogs(open).await;
        self.session.client.terminate().await;
    }

    /// A record as Pi sent it, which a wake's replay does not repeat.
    async fn observe(&mut self, record: Value) {
        match record["type"].as_str() {
            Some("compaction_start") => {
                self.compacting = true;
                self.session.compaction.compaction_started();
            }
            Some("compaction_end") => {
                self.compacting = false;
                if self.session.compaction.compaction_ended() {
                    let session = self.session.clone();
                    tokio::spawn(async move { session.clear_compaction().await });
                }
                self.rejected_held = 0;
                // Sent before the end is handled, so a probe finds the prompt there.
                for prompt in std::mem::take(&mut self.held) {
                    let wanted = self.current.as_ref().is_some_and(|live| {
                        live.turn.provider_turn_id() == prompt.turn_id && !live.turn.interrupted
                    });
                    if !wanted || self.stopping() {
                        continue;
                    }
                    let turn_id = prompt.turn_id.clone();
                    if self.send_prompt(prompt).await.is_ok() {
                        self.released = Some(turn_id);
                    }
                }
            }
            Some("extension_ui_request") if record["method"] == "setStatus" => {
                if let Some(statuses) = &mut self.rewinding {
                    statuses.push(record);
                    return;
                }
            }
            _ => {}
        }
        self.handle(record).await;
        self.released = None;
        if self.prompts.is_empty()
            && let Some((install, reply)) = self.parked.take()
        {
            let _ = reply.send(self.install(*install).await);
        }
    }

    /// `handleSessionEvent`.
    async fn handle(&mut self, record: Value) {
        let kind = record["type"].as_str().unwrap_or_default();
        let method = record["method"].as_str().unwrap_or_default();
        if kind == "extension_ui_request" && method == "setStatus" {
            if record["statusKey"] == pi_compaction::POINT_STATUS {
                self.session.compaction.point_reported(&record);
            } else if let Some(event) = self.session.extension_status(&record) {
                self.emit(vec![event]).await;
            }
            return;
        }
        let dialog = kind == "extension_ui_request"
            && matches!(method, "select" | "confirm" | "input" | "editor");
        // A call that is still open belongs to the turn that started it, even after that ended.
        let owner = matches!(kind, "tool_execution_update" | "tool_execution_end")
            .then(|| self.open_tools.get(str_field(&record, "toolCallId")?))
            .flatten()
            .cloned();
        if self.current.is_none()
            && let Some(records) = &mut self.wake
            && owner.is_none()
            && !dialog
            && kind != "response"
        {
            let status = match kind {
                "agent_start" => Some("running"),
                "agent_settled" => Some("ready"),
                _ => None,
            };
            records.push(record);
            if let Some(status) = status {
                self.write(vec![self.session.status_event(status, None)])
                    .await;
            }
            return;
        }
        match kind {
            "tool_execution_start" => {
                if let Some(live) = &mut self.current {
                    live.turn.saw_activity = true;
                    let owner = live.turn.provider_turn_id().to_owned();
                    self.on_tool(owner, &record, "start").await;
                }
            }
            "tool_execution_update" | "tool_execution_end" => {
                let phase = if kind == "tool_execution_end" {
                    "end"
                } else {
                    "update"
                };
                if let Some(owner) = owner.or_else(|| self.current_id().map(str::to_owned)) {
                    self.on_tool(owner, &record, phase).await;
                }
            }
            "extension_ui_request" if dialog => self.on_dialog(&record).await,
            "extension_ui_request" if method == "notify" => self.on_notice(&record).await,
            "extension_ui_request"
                if method == "setWidget" && record["widgetKey"] == "subagent-async" =>
            {
                for runs in AsyncRuns::snapshots(&record) {
                    self.runs.remember(runs);
                    for (run, owner) in self.runs.reported() {
                        self.update_run(&run, &owner).await;
                    }
                }
            }
            "message_end" if record["message"]["role"] == "custom" => {
                self.on_notice(&record).await;
            }
            "extension_error" if self.current.is_none() => self.extension_errors.push(record),
            "response" => self.on_response(&record).await,
            "agent_start" if self.current.is_none() => self.on_wake(record).await,
            _ => self.on_turn_record(kind, &record).await,
        }
    }

    /// Pi starts work nobody asked for: a run is offered for it, and it is kept until then.
    async fn on_wake(&mut self, record: Value) {
        if self.stopping() {
            return;
        }
        if !self.session.registered.load(Ordering::SeqCst) {
            return self.session.client.terminate().await;
        }
        self.wake = Some(vec![record]);
        if self.rewinding.is_some() {
            return self.stop_wake().await;
        }
        self.write(vec![self.session.status_event("running", None)])
            .await;
        self.providers.continuations.offer(continuations::Offer {
            command: continuations::dispatch_command(
                &self.session.thread_id,
                "Background task completed.",
                json!({"source": {"kind": "background_task"}, "outcome": "updated",
                    "summary": "Background activity updated"}),
                "provider",
            ),
            work: Some(Arc::new(super::pi::OfferedWake(Arc::downgrade(
                &self.session,
            )))),
        });
        // The wake's run holds the session now.
        self.runs.release_all();
    }

    fn turn_mut(&mut self, id: &str) -> Option<&mut PiTurn> {
        match &mut self.current {
            Some(live) if live.turn.provider_turn_id() == id => Some(&mut live.turn),
            _ => self
                .ended
                .iter_mut()
                .find(|turn| turn.provider_turn_id() == id),
        }
    }

    /// Events of a turn that may have ended; Stop closed what such a turn left open.
    async fn emit_for(&self, owner: &str, events: Vec<Event>) {
        if self.current_id() == Some(owner) {
            return self.emit(events).await;
        }
        let stopped = self
            .ended
            .iter()
            .any(|turn| turn.provider_turn_id() == owner && turn.was_interrupted());
        if !stopped {
            self.write(events).await;
        }
    }

    async fn on_tool(&mut self, owner: String, record: &Value, phase: &str) {
        let Some(call) = str_field(record, "toolCallId") else {
            return;
        };
        if phase == "end" {
            self.open_tools.remove(call);
        } else {
            self.open_tools
                .entry(call.to_owned())
                .or_insert_with(|| owner.clone());
        }
        let tool = str_field(record, "toolName").unwrap_or("tool");
        let thread_id = self.session.thread_id.clone();
        let hub = self.providers.command_output.clone();
        let Some(turn) = self.turn_mut(&owner) else {
            return;
        };
        if phase == "update" && matches!(tool, "bash" | "powershell") {
            if let Some((item, chunk)) = turn.live_output(call, &record["partialResult"]) {
                hub.append(&thread_id, &item, &chunk);
            }
            return;
        }
        let mut events = turn.on_tool(record, phase);
        let mut launched = None;
        if tool == "subagent" {
            let (rows, run) = turn.on_subagent_call(record, phase == "end");
            events.extend(rows);
            launched = run;
        }
        self.emit_for(&owner, events).await;
        if let Some(run) = launched
            && self.runs.launch(run.clone(), &owner, call)
        {
            self.update_run(&run, &owner).await;
        }
        self.forget_ended();
    }

    async fn update_run(&mut self, run: &str, owner: &str) {
        let idle = self.current.is_none();
        let mut runs = std::mem::take(&mut self.runs);
        let events = match self.turn_mut(owner) {
            Some(turn) => runs.update(run, turn, idle),
            None => Vec::new(),
        };
        self.runs = runs;
        self.emit_for(owner, events).await;
        self.forget_ended();
    }

    /// Drops the ended turns nothing reports to any more.
    fn forget_ended(&mut self) {
        let (last, tools, runs) = (&self.last_ended, &self.open_tools, &self.runs);
        self.ended.retain(|turn| {
            let id = turn.provider_turn_id();
            last.as_deref() == Some(id) || tools.values().any(|owner| owner == id) || runs.owns(id)
        });
    }

    async fn on_dialog(&mut self, record: &Value) {
        let turn = self.current.as_ref().map(|live| &live.turn);
        let provider_thread_id = lock(&self.session.provider_thread_id).clone();
        let place = Place {
            thread_id: &self.session.thread_id,
            provider_thread_id: provider_thread_id.as_deref(),
            provider_session_id: &self.session.id,
            instance_id: &self.session.instance_id,
            turn: turn.map(|turn| Owner {
                run_id: &turn.ctx.run_id,
                root_node_id: &turn.ctx.root_node_id,
                provider_turn_id: turn.provider_turn_id(),
            }),
        };
        let args = turn.into_iter().flat_map(PiTurn::tool_args);
        match self.dialogs.open(record, &place, args) {
            Some(Opened::Answer(response)) => {
                let _ = self.session.client.send(&response).await;
            }
            Some(Opened::Shown(events)) => self.emit(events).await,
            None => {}
        }
    }

    /// `notify`, or a displayed `pi.sendMessage` record: on the running turn, or the last one.
    async fn on_notice(&mut self, record: &Value) {
        let (prefix, text, level) = if record["type"] == "message_end" {
            let text = pi_adapter::content_text(&record["message"]["content"]);
            let shown = record["message"]["display"] == true;
            ("custom", if shown { text } else { String::new() }, "info")
        } else {
            let level = match str_field(record, "notifyType") {
                Some("warning") => "warning",
                Some("error") => "error",
                _ => "info",
            };
            let text = str_field(record, "message").unwrap_or_default();
            ("notify", text.to_owned(), level)
        };
        // Extensions start again with a rewound session; what they say then belongs to no turn.
        if text.is_empty() || self.rewinding.is_some() {
            return;
        }
        let Some(owner) = self
            .current_id()
            .map(str::to_owned)
            .or_else(|| self.last_ended.clone())
        else {
            return;
        };
        if let Some(turn) = self.turn_mut(&owner) {
            let events = turn.notice(prefix, &text, Some(level));
            self.emit(events).await;
        }
    }

    /// A record that only a running turn has a use for.
    async fn on_turn_record(&mut self, kind: &str, record: &Value) {
        let released = self.released.as_deref() == self.current_id();
        let Some(live) = &mut self.current else {
            return;
        };
        let turn = &mut live.turn;
        match kind {
            "agent_start" => {
                turn.saw_activity = true;
                turn.native_aborted = false;
                live.probe_generation += 1;
            }
            "message_start" => {
                let role = str_field(&record["message"], "role");
                turn.message_started(role);
                if role == Some("user")
                    && let Some(message_id) = turn.unread_steers.pop_front()
                {
                    self.steer_status(&message_id, "completed", true).await;
                }
            }
            "message_update" => {
                turn.saw_activity = true;
                // Pi ends the retry only after the message; streamed output is recovery.
                live.writer.emit(turn.recover_retry());
                live.writer.emit(turn.live_usage(&record["usage"]));
                live.writer
                    .emit(turn.on_message_update(&record["assistantMessageEvent"]));
            }
            "message_end" if record["message"]["role"] == "assistant" => {
                live.writer.emit(turn.on_assistant_end(&record["message"]));
                // Some providers report usage only here, and a background compaction starts on it.
                if super::background_compaction::enabled(&self.providers) {
                    live.writer
                        .emit(turn.live_usage(&record["message"]["usage"]));
                }
            }
            "compaction_start" => {
                live.probe_generation += 1;
                live.writer.emit(turn.on_compaction_start());
            }
            "compaction_end" => {
                live.writer.emit(turn.on_compaction_end(record));
                if (turn.settle_when_idle || !turn.saw_activity) && !released {
                    let after_activity = turn.settle_when_idle;
                    self.probe(after_activity, 1, Duration::ZERO);
                }
            }
            "auto_retry_start" => live.writer.emit(turn.on_retry_start(record)),
            "auto_retry_end" => live.writer.emit(turn.on_retry_end(record)),
            "extension_error" => live.writer.emit(turn.extension_error(record)),
            // Pi's exit settles the turn.
            "agent_settled" if turn.interrupted => {
                let id = turn.provider_turn_id().to_owned();
                self.end_stopped(&id).await;
            }
            "agent_settled" => {
                turn.native_aborted = record["aborted"] == true;
                turn.settle_when_idle = true;
                live.probe_generation += 1;
                let id = turn.provider_turn_id();
                let prompt_open = live.adopted_wake
                    && self
                        .prompts
                        .iter()
                        .any(|prompt| prompt.turn_id == id && prompt.steer.is_none());
                if !prompt_open {
                    self.probe(true, 1, Duration::ZERO);
                }
            }
            _ => {}
        }
    }

    /// `emitSteerStatus`, read once what the turn wrote before it is stored.
    async fn steer_status(&self, message_id: &str, status: &str, at_prompt_start: bool) {
        let Some(live) = &self.current else {
            return;
        };
        live.writer.flush().await;
        let event = steer_item_update(
            self.providers.engine(),
            &live.turn.ctx.thread_id,
            &live.turn.ctx.run_id,
            message_id,
            status,
            at_prompt_start,
            DRIVER,
            &live.turn.ctx.instance_id,
        )
        .await;
        live.writer.emit(event.into_iter().collect());
    }

    /// `scheduleSettleProbe`: asks Pi whether it is idle without holding up its records.
    fn probe(&self, after_activity: bool, attempt: u32, delay: Duration) {
        let Some(live) = &self.current else {
            return;
        };
        let (turn_id, generation) = (
            live.turn.provider_turn_id().to_owned(),
            live.probe_generation,
        );
        let (session, answers) = (self.session.clone(), self.answers.0.clone());
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let state = session
                .request(json!({"type": "get_state"}), SHORT_TIMEOUT)
                .await
                .ok();
            let _ = answers.send(Answer::Probe(Probe {
                turn_id,
                generation,
                after_activity,
                attempt,
                state,
            }));
        });
    }

    async fn answer(&mut self, answer: Answer) {
        match answer {
            Answer::Probe(probe) => self.on_probe(probe).await,
            Answer::QueueCleared { turn_id, texts } => {
                if self.current_id() != Some(&turn_id) || texts.is_empty() {
                    return;
                }
                let count = texts.len();
                let noun = if count == 1 { "message" } else { "messages" };
                let mut parts = vec![format!(
                    "Stop cleared {count} queued {noun} Pi had not read:"
                )];
                parts.extend(texts.into_iter().filter(|text| !text.is_empty()));
                let message: String = parts.join("\n\n").chars().take(2000).collect();
                if let Some(live) = &mut self.current {
                    live.writer
                        .emit(live.turn.notice("queue-cleared", &message, None));
                }
            }
            Answer::Aborted { turn_id } => self.end_stopped(&turn_id).await,
        }
    }

    /// `t3.settle_probe`: Pi is idle when it neither streams, compacts nor holds messages. A
    /// failed probe after activity is retried, then Pi is stopped.
    async fn on_probe(&mut self, probe: Probe) {
        let Some(live) = &mut self.current else {
            return;
        };
        let turn = &mut live.turn;
        if turn.provider_turn_id() != probe.turn_id
            || live.probe_generation != probe.generation
            || (!probe.after_activity && turn.saw_activity)
            || turn.compacting()
        {
            return;
        }
        if self
            .compacts
            .iter()
            .any(|sent| sent.turn_id == probe.turn_id)
            || self
                .prompts
                .iter()
                .any(|sent| sent.turn_id == probe.turn_id)
        {
            turn.settle_when_idle = true;
            return;
        }
        let Some(state) = probe.state else {
            if !probe.after_activity {
                self.settle().await;
            } else if probe.attempt < SETTLE_PROBE_MAX_ATTEMPTS {
                self.probe(true, probe.attempt + 1, SETTLE_PROBE_RETRY_DELAY);
            } else {
                self.session.stop_requested.store(true, Ordering::SeqCst);
                self.session.client.terminate().await;
            }
            return;
        };
        if state["isStreaming"] != true
            && state["isCompacting"] != true
            && state["pendingMessageCount"].as_f64().unwrap_or(0.0) == 0.0
        {
            turn.settle_when_idle = false;
            self.session.adopt_session_file(&state);
            self.settle().await;
        }
    }

    async fn on_response(&mut self, record: &Value) {
        match str_field(record, "command") {
            Some("compact") => self.on_compact_response(record).await,
            command => self.on_prompt_response(command, record).await,
        }
    }

    async fn on_compact_response(&mut self, record: &Value) {
        let sent = self.compacts.pop_front();
        let Some(live) = self.current.as_mut().filter(|live| {
            sent.as_ref()
                .is_some_and(|sent| sent.turn_id == live.turn.provider_turn_id())
        }) else {
            return;
        };
        let turn = &mut live.turn;
        let settle_when_idle = turn.settle_when_idle;
        let idle_candidate = settle_when_idle || (turn.command_only && !turn.saw_activity);
        let steered = sent.is_some_and(|sent| sent.steer);
        match record["success"].as_bool() {
            Some(true) => {}
            Some(false) if turn.compacting() => return,
            Some(false) if steered => eprintln!("provider: Pi rejected a compact steer."),
            Some(false) if turn.compaction_cancelled => {
                // Pi fails a cancelled compact too; that is a stop, not a turn failure.
                if !turn.saw_activity {
                    self.probe(false, 1, Duration::ZERO);
                }
                return;
            }
            Some(false) => {
                turn.failure = Some(rejection(record, "Pi compact failed."));
                return self.settle().await;
            }
            None => return,
        }
        if idle_candidate {
            self.probe(settle_when_idle, 1, Duration::ZERO);
        }
    }

    async fn on_prompt_response(&mut self, command: Option<&str>, record: &Value) {
        // Pi omits the id on some responses; those answer the oldest prompt.
        let at = (command == Some("prompt"))
            .then(|| match str_field(record, "id") {
                Some(id) => self.prompts.iter().position(|prompt| prompt.id == id),
                None => Some(0),
            })
            .flatten();
        let prompt = at.and_then(|at| self.prompts.remove(at));
        let current = self.current_id().map(str::to_owned);
        let ours = prompt
            .as_ref()
            .is_some_and(|prompt| Some(&prompt.turn_id) == current.as_ref());
        let rejected = record["success"] == false;
        if rejected
            && ours
            && self.compacting
            && str_field(record, "error")
                .is_some_and(|error| error.starts_with(COMPACTING_REJECTION))
        {
            if let Some(prompt) = prompt {
                self.held.insert(self.rejected_held, prompt);
                self.rejected_held += 1;
            }
            return;
        }
        let starts_turn = prompt.as_ref().is_some_and(|prompt| prompt.steer.is_none());
        let others_open = self
            .prompts
            .iter()
            .any(|prompt| Some(&prompt.turn_id) == current.as_ref());
        let Some(live) = &mut self.current else {
            return;
        };
        let turn = &mut live.turn;
        let disposition = str_field(&record["data"], "disposition");
        if record["success"] == true && ours && starts_turn && disposition == Some("handled") {
            turn.command_only = true;
        }
        let settle_when_idle = turn.settle_when_idle;
        let idle_candidate =
            ours && (settle_when_idle || (turn.command_only && !turn.saw_activity)) && !others_open;
        if record["success"] == true {
            let adopted = live.adopted_wake;
            // Consumed input may emit no agent_settled; the probe is behind the earlier records.
            let probe = idle_candidate
                || (ours && starts_turn && adopted && (settle_when_idle || turn.command_only));
            if ours
                && disposition == Some("queued")
                && let Some(message_id) = prompt.and_then(|prompt| prompt.steer)
            {
                turn.unread_steers.push_back(message_id.clone());
                self.steer_status(&message_id, "pending", false).await;
            }
            if probe {
                self.probe(adopted || settle_when_idle, 1, Duration::ZERO);
            }
            return;
        }
        if !rejected {
            return;
        }
        if command == Some("steer") || (prompt.is_some() && !starts_turn) {
            // A refused steer refuses only that message; its turn goes on.
            eprintln!("provider: Pi rejected a steer message.");
            if idle_candidate {
                self.probe(settle_when_idle, 1, Duration::ZERO);
            }
            return;
        }
        if !(command == Some("parse") || (command == Some("prompt") && ours)) {
            return;
        }
        let failure = rejection(record, "Pi rejected the prompt.");
        if live.adopted_wake && command == Some("prompt") {
            live.rejected_prompt = Some(failure);
            turn.settle_when_idle = true;
            self.probe(true, 1, Duration::ZERO);
        } else {
            turn.failure = Some(failure);
            self.settle().await;
        }
    }

    /// `finalizeTurn` and the run's own settlement.
    async fn settle(&mut self) {
        if let Some(ending) = self.end_turn(false).await {
            self.finish_run(ending).await;
        }
    }

    /// Ends the turn; its run still has to settle.
    async fn end_turn(&mut self, exited: bool) -> Option<Ending> {
        let live = self.current.as_mut()?;
        let events = live.turn.close_open_work();
        live.writer.emit(events);
        let open = self.dialogs.take_all();
        self.cancel_dialogs(open).await;
        let live = self.current.as_mut()?;
        // Stop clears Pi's queue, so an unread steer was dropped; otherwise Pi read it.
        let steers = std::mem::take(&mut live.turn.unread_steers);
        let status = if live.turn.was_interrupted() {
            "cancelled"
        } else {
            "completed"
        };
        for message_id in steers {
            self.steer_status(&message_id, status, false).await;
        }
        let mut live = self.current.take()?;
        let session = self.session.clone();
        let tree = match live.stop_refs.take() {
            Some(refs) => refs,
            None if exited => None,
            None => session.capture_tree_refs(REQUEST_TIMEOUT).await,
        };
        let usage = if exited {
            None
        } else {
            session
                .request(json!({"type": "get_session_stats"}), SHORT_TIMEOUT)
                .await
                .ok()
                .and_then(|stats| live.turn.usage_from_stats(&stats))
        };
        if let Some(rejected) = live.rejected_prompt.take() {
            live.turn.failure = Some(rejected);
        }
        let native_id = lock(&session.native_thread_id).clone();
        let native_ref_value = native_ref(&native_id, "strong");
        let (status, mut finished) = live.turn.finish(tree.as_ref(), usage, &native_ref_value);
        let failure = (status == "failed")
            .then(|| live.turn.failure.clone())
            .flatten();
        let failure_row =
            finished.pop_if(|event| status == "failed" && event.payload["type"] == "error");
        let mut terminal = vec![match &failure {
            Some(failure) => session.status_event("error", failure["message"].as_str()),
            None => session.status_event("ready", None),
        }];
        terminal.extend(finished);
        let started = &mut live.started;
        started.provider_thread["providerSessionId"] = json!(session.id);
        started.provider_thread["nativeThreadRef"] = native_ref_value;
        if let Some(tree) = &tree {
            started.provider_thread["nativeConversationHeadRef"] = tree
                .leaf_id
                .as_ref()
                .map_or(Value::Null, |leaf| native_ref(leaf, "strong"));
        }
        let now = now_iso();
        let mut idle = started.provider_thread.clone();
        idle["status"] = json!("idle");
        idle["updatedAt"] = json!(now);
        let retained = tree.and_then(|tree| tree.retained);
        let rewound = match retained {
            Some(retained) => {
                let (thread, run_id) = (idle.clone(), started.run_id.clone());
                let read = self.providers.engine().read(move |connection| {
                    rollback::native_rewind(connection, &thread, &retained, &run_id)
                });
                read.await.unwrap_or_else(|error| {
                    eprintln!("pi: the turns an extension took back stay: {error}");
                    Vec::new()
                })
            }
            None => Vec::new(),
        };
        terminal.push(
            started
                .tag(Event::new(
                    &started.thread_id,
                    "provider-thread.updated",
                    &now,
                    idle,
                ))
                .driver(Some(DRIVER)),
        );
        terminal.extend(rewound);
        terminal.extend(failure_row);
        live.turn.settled = true;
        self.last_ended = Some(live.turn.provider_turn_id().to_owned());
        Some(Ending {
            live,
            status,
            terminal,
        })
    }

    async fn finish_run(&mut self, ending: Ending) {
        let Ending {
            live,
            status,
            terminal,
        } = ending;
        let engine = self.providers.engine();
        let started = &live.started;
        if live.settled || run_settled(engine, &started.run_id).await {
            live.writer.finish(terminal, Vec::new()).await;
        } else {
            let settled = finalize(engine, started, status, terminal).await;
            live.writer
                .finish(settled, checkpoint_effects(started))
                .await;
        }
        self.ended.push(live.turn);
        self.forget_ended();
        if !self.session.gone.load(Ordering::SeqCst) {
            schedule_idle_stop(
                self.providers.clone(),
                self.session.clone(),
                live.generation,
            );
        }
    }

    /// Pi's process is gone.
    async fn exited(mut self) {
        let session = self.session.clone();
        // T3 closed it, or it never served its thread: whoever closed it tells the story.
        let closed =
            session.gone.swap(true, Ordering::SeqCst) || !session.registered.load(Ordering::SeqCst);
        // Pi ending with nothing in flight is an idle exit, not a failure.
        let ended = self.stopping()
            || (!self.has_pending_work()
                && self.runs.is_idle()
                && self.dialogs.is_empty()
                && !self.compacting
                && self.prompts.is_empty());
        let engine = self.providers.engine().clone();
        let threads = vec![session.thread_id.clone()];
        let released_at = now_iso();
        let released = if closed {
            Vec::new()
        } else {
            super::released_work(&engine, threads.clone(), &session.id, !ended).await
        };
        self.wake = None;
        self.open_tools.clear();
        if let Some((_, reply)) = self.parked.take() {
            let _ = reply.send(Err(
                "Pi transport closed while awaiting prompt acknowledgment".into(),
            ));
        }
        lock(&session.mcp).take();
        let interrupted = self
            .current
            .as_ref()
            .is_some_and(|live| live.turn.interrupted);
        let message = if interrupted {
            "Pi process was stopped."
        } else {
            PROCESS_EXITED
        };
        let killed = !closed && session.killed.load(Ordering::SeqCst) && self.current.is_some();
        if killed {
            self.write(vec![session.exit_event(message)]).await;
        }
        let mut unsettled = None;
        if let Some(live) = &mut self.current {
            live.turn.failure = (!interrupted)
                .then(|| pi_adapter::failure(PROCESS_EXITED, "transport_error", None));
            unsettled = self.end_turn(true).await;
            if let Some(ending) = &mut unsettled {
                // The failure row is the run's own, written as it settles.
                let failure_row = ending
                    .terminal
                    .pop_if(|event| event.payload["type"] == "error");
                let live = &mut ending.live;
                if killed {
                    let rest = ending.terminal.split_off(1);
                    let told = std::mem::replace(&mut ending.terminal, rest);
                    live.writer.emit(told);
                    live.writer.flush().await;
                    session.end_told.send_replace(true);
                    // The force stop settles the run, and leaves its thread idle, first.
                    live.settled =
                        tokio::time::timeout(KILL_SETTLE_TIMEOUT, live.settled_by_command.as_mut())
                            .await
                            .is_ok();
                    if live.settled {
                        ending
                            .terminal
                            .retain(|event| event.kind != "provider-thread.updated");
                    }
                }
                live.writer.emit(std::mem::take(&mut ending.terminal));
                live.writer.flush().await;
                ending.terminal.extend(failure_row);
            }
        } else if !closed {
            let open = self.dialogs.take_all();
            self.cancel_dialogs(open).await;
        }
        if !closed {
            self.providers.pi.forget(&session).await;
            // The adapter tells its end, then the release that follows.
            if ended {
                self.write(vec![session.status_event("stopped", None)])
                    .await;
                self.write(vec![session.status_event("stopped", None)])
                    .await;
            } else {
                if !killed {
                    self.write(vec![session.exit_event(message)]).await;
                }
                let records = vec![session.exit_event(failure::STREAM_CLOSED)];
                super::record_exit(&engine, records, threads, &session.id, DRIVER).await;
            }
            super::end_released(&engine, released, released_at).await;
        }
        if let Some(ending) = unsettled {
            self.finish_run(ending).await;
        }
        session.end_told.send_replace(true);
        session.ended.send_replace(true);
    }
}

fn rejection(record: &Value, fallback: &str) -> Value {
    pi_adapter::failure(
        str_field(record, "error").unwrap_or(fallback),
        "provider_error",
        None,
    )
}
