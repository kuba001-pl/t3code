//! How a Codex run starts: its thread is loaded, created or forked, then a prompt, a `/goal`
//! command or `/compact` opens the run's first native turn (`startTurn`, `runGoalCommand` and
//! `compactThread` in `CodexAdapterV2.ts`).

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

use super::acp::{AcpClient, AcpError, Inbound};
use super::codex::{
    ActiveTurn, CodexSession, GOAL_STARTED, NativeTurn, late_messages, native_turn_id,
    open_session, release_after, service_tier, thread_config, turn_permissions, write_by_thread,
};
use super::codex_adapter::{self, CodexContext, CodexTurn};
use super::codex_goals::{describe, restart_text, too_long};
use super::codex_run::Run;
use super::handoffs::Handoffs;
use super::{
    Event, ProviderError, Providers, RunStartContext, Started, begin_run, checkpoint_effects,
    failed, finalize, lock, session_events,
};
use crate::mcp::sessions::McpProviderSessionConfig;
use crate::orchestration::goal_command::{self, GoalCommand};
use crate::orchestration::restart::CONTINUE_PROMPT;
use crate::orchestration::{handoff, str_field};
use crate::server_config::read_settings;
use crate::time::now_iso;

/// `CODEX_APP_SERVER_REQUEST_DEADLINE`.
const DEADLINE: Duration = Duration::from_secs(120);

/// Why a turn did not start (`makeProviderFailure`): only text T3 knows is shown.
enum Refused {
    /// T3's own words.
    Known(String),
    /// Codex refused a request.
    Request(&'static str, AcpError),
    /// Only the log says it.
    Other(String),
}

impl Refused {
    async fn text(&self, client: &AcpClient) -> String {
        static GOAL: LazyLock<Regex> = LazyLock::new(|| {
            #[allow(clippy::expect_used)]
            Regex::new(r"^goal objective must (?:not be empty|be at most \d{1,6} characters)$")
                .expect("a valid built-in pattern")
        });
        match self {
            Self::Known(text) => text.clone(),
            Self::Request(_, AcpError::Closed) => format!(
                "The provider could not start this turn: the {}",
                client.exit_reason().await
            ),
            Self::Request("thread/goal/set", AcpError::Rpc { message, .. })
                if GOAL.is_match(message) =>
            {
                format!("Codex rejected the goal: {message}.")
            }
            Self::Request(_, AcpError::Rpc { message, .. }) => {
                access_refusal(message).unwrap_or_else(|| super::START_FAILED.to_owned())
            }
            _ => super::START_FAILED.to_owned(),
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Known(text) | Self::Other(text) => text.clone(),
            Self::Request(method, error) => format!("{method}: {error}"),
        }
    }
}

/// What a run's first step came to.
enum Opening {
    Turn {
        turn: Box<CodexTurn>,
        /// The `turn/start` request; `/compact` has none.
        request: Value,
        /// Codex accepted the turn but has not started it.
        queued: bool,
    },
    /// A goal command was answered without a native turn: the events that settle its run.
    Answered(Vec<Event>),
}

/// A run whose thread is loaded and recorded as running, before its first native turn.
struct Starting {
    providers: Arc<Providers>,
    session: Arc<CodexSession>,
    start: RunStartContext,
    started: Started,
    native: String,
    route: mpsc::UnboundedReceiver<Inbound>,
    /// Messages for the run itself.
    backlog: VecDeque<Inbound>,
    models: Vec<Value>,
    effort: Option<String>,
    mcp: Option<McpProviderSessionConfig>,
    handoffs: Handoffs,
    /// Codex took no history natively, so the prompt carries it.
    inline: bool,
    /// The prompt with its history and notes.
    prompt: String,
    /// Codex continues the stopped turn by itself, without a prompt.
    resumes: bool,
}

impl Starting {
    fn client(&self) -> Arc<AcpClient> {
        self.session.client()
    }

    async fn request(&self, method: &'static str, params: Value) -> Result<Value, Refused> {
        match tokio::time::timeout(DEADLINE, self.client().request(method, params)).await {
            Ok(answer) => answer.map_err(|error| Refused::Request(method, error)),
            Err(_) => Err(Refused::Known(format!(
                "Codex app-server did not answer {method} within 2 minutes."
            ))),
        }
    }

    async fn write(&self, events: Vec<Event>) {
        if let Err(error) = write_by_thread(self.providers.engine(), events).await {
            eprintln!("codex: failed to record a starting turn: {error}");
        }
    }

    /// Records the goal when it changed; the thread's later records carry it too.
    async fn show_goal(&mut self) {
        let events = self.session.goal_update(&self.native);
        self.keep_goal(events).await;
    }

    async fn keep_goal(&mut self, events: Vec<Event>) {
        let events = self.goal_records(events);
        self.write(events).await;
    }

    fn goal_records(&mut self, events: Vec<Event>) -> Vec<Event> {
        if let Some(event) = events.last() {
            self.started.provider_thread["goal"] = event.payload["goal"].clone();
        }
        events
            .into_iter()
            .map(|event| self.started.tag(event))
            .collect()
    }

    /// Codex's goal reports and turns no run owns are handled now; the rest waits for the run.
    async fn take(&mut self, message: Inbound) -> Result<(), Refused> {
        let events = match &message {
            Inbound::Exited => {
                return Err(Refused::Request("turn/start", AcpError::Closed));
            }
            Inbound::Notification { method, params } if params["threadId"] == self.native => {
                match method.as_str() {
                    "turn/started" => {
                        let turn = params["turn"]["id"].as_str().unwrap_or_default();
                        self.session.stop_orphan(&self.native, turn, false).await
                    }
                    "turn/completed"
                    | "thread/closed"
                    | "thread/goal/updated"
                    | "thread/goal/cleared" => self.session.on_goal_message(method, params),
                    _ => {
                        self.backlog.push_back(message);
                        return Ok(());
                    }
                }
            }
            _ => {
                self.backlog.push_back(message);
                return Ok(());
            }
        };
        self.keep_goal(events).await;
        Ok(())
    }

    /// A prompt sent while Codex still runs a turn no run owns would join that turn.
    async fn wait_for_orphan(&mut self) -> Result<(), Refused> {
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            while let Ok(message) = self.route.try_recv() {
                self.take(message).await?;
            }
            if self.session.goals.orphan(&self.native).is_none() {
                return Ok(());
            }
            match tokio::time::timeout_at(deadline, self.route.recv()).await {
                Ok(Some(message)) => self.take(message).await?,
                Ok(None) => return Err(Refused::Request("turn/start", AcpError::Closed)),
                Err(_) => {
                    return Err(Refused::Other(
                        "Codex did not report the end of the previous turn within 2 minutes; the new turn was not started.".to_owned(),
                    ));
                }
            }
        }
    }

    fn input(&self, text: &str) -> Result<Value, Refused> {
        codex_input(
            &self.providers,
            &self.start.attachments,
            self.start.instance_id(),
            self.start.model(),
            text,
        )
        .map_err(|error| match error {
            InputError::Unreadable(_) => Refused::Known(
                "The provider could not start this turn: an attachment could not be read. Retry the turn; if it keeps failing, check the provider setup and server logs.".to_owned(),
            ),
            InputError::Empty => Refused::Other(error.to_string()),
        })
    }

    /// Opens the run: with a turn, or settled at once by a goal command that needs none.
    async fn open(mut self) {
        let opened = self.first_turn().await;
        let native = self.native.clone();
        let error = match opened {
            Ok(Opening::Turn {
                turn,
                request,
                queued,
            }) => {
                self.session.goals.drop_load(&native);
                if !handoff::is_slash_command("user", &self.start.raw_text) {
                    let run_id = &self.started.run_id;
                    let told = if self.inline {
                        self.handoffs.marked(&self.start, run_id, "inline")
                    } else {
                        self.handoffs.side_chat_told(&self.start, run_id)
                    };
                    self.write(told).await;
                }
                return self.run(*turn, request, queued);
            }
            Ok(Opening::Answered(events)) => return self.settle(events).await,
            Err(error) => error,
        };
        eprintln!("provider: codex turn not started: {}", error.detail());
        if self.providers.engine().stopping.load(Ordering::SeqCst) {
            return;
        }
        // `forgetProviderThreadLoaded`: the next run loads the thread again.
        if let Some(load) = lock(&self.session.loaded).get_mut(&native) {
            load.key.clear();
        }
        let message = error.text(&self.client()).await;
        let events = self.session.end_restart_load(&native, true).await;
        self.keep_goal(events).await;
        let events =
            super::failed_start_terminal_with(self.providers.engine(), &self.started, &message)
                .await;
        self.settle(events).await;
    }

    /// The run ended without a native turn.
    async fn settle(mut self, mut events: Vec<Event>) {
        if super::run_settled(self.providers.engine(), &self.started.run_id).await {
            events.clear();
        }
        if let Some(thread) = events.last() {
            self.session
                .goals
                .remember(&self.native, &self.started.thread_id, &thread.payload);
        }
        let effects = if events.is_empty() {
            Vec::new()
        } else {
            checkpoint_effects(&self.started)
        };
        let written = self.providers.engine().write(events, effects).await;
        if let Err(error) = written {
            eprintln!("codex: failed to record a run that did not start: {error}");
        }
        late_messages(
            &self.providers,
            &self.session,
            &mut self.backlog,
            &mut self.route,
        )
        .await;
        release_after(self.providers, self.session, self.started, self.native);
    }

    async fn first_turn(&mut self) -> Result<Opening, Refused> {
        let raw = self.start.raw_text.clone();
        // A note about lost work makes a continuation an ordinary prompt.
        let restarted = self.start.run["restartContinuationOfRunId"].is_string();
        let continuation = self.resumes || restarted && raw == CONTINUE_PROMPT;
        let attachments = self.start.attachments.len();
        if attachments == 0 && raw.trim().eq_ignore_ascii_case("/compact") {
            return self.compact().await;
        }
        if !continuation && let Some(command) = goal_command::parse(&raw, attachments) {
            return self.goal(command).await;
        }
        let native = self.native.clone();
        let run_id = self.started.run_id.clone();
        let (continues, events) = self
            .session
            .continues_restart(&native, &run_id, continuation && restarted)
            .await
            .map_err(Refused::Other)?;
        self.keep_goal(events).await;
        let recorded = self.start.provider_thread["goal"].clone();
        if !continuation
            && recorded["status"] == "paused"
            && recorded["resumeOnWake"] == true
            && self.session.goals.known(&native).is_none()
        {
            self.session
                .read_goal(&native, &recorded)
                .await
                .map_err(|error| Refused::Request("thread/goal/get", error))?;
        }
        if !continuation && self.session.goals.paused_for_wake(&native) {
            let input = self.input(&self.prompt)?;
            return self.activate(input).await;
        }
        self.apply_name().await;
        let input = if continuation {
            json!([])
        } else {
            self.input(&self.prompt)?
        };
        self.native_turn(input, continues).await
    }

    async fn apply_name(&self) {
        if !self.start.thread_title.is_empty() {
            self.session
                .apply_thread_name(&self.native, &self.start.thread_title)
                .await;
        }
    }

    async fn compact(&mut self) -> Result<Opening, Refused> {
        while let Ok(message) = self.route.try_recv() {
            self.take(message).await?;
        }
        self.request("thread/compact/start", json!({"threadId": self.native}))
            .await?;
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            let message = match tokio::time::timeout_at(deadline, self.route.recv()).await {
                Ok(Some(message)) => message,
                Ok(None) => return Err(Refused::Request("thread/compact/start", AcpError::Closed)),
                Err(_) => {
                    return Err(Refused::Other(
                        "Codex did not start the compaction.".to_owned(),
                    ));
                }
            };
            if let Inbound::Notification { method, params } = &message
                && method == "turn/started"
                && params["threadId"] == self.native
                && let Some(id) = params["turn"]["id"].as_str()
            {
                let mut turn = CodexTurn::new(self.context(id));
                turn.turn_started_at =
                    codex_adapter::codex_timestamp(params["turn"]["startedAt"].as_i64());
                return Ok(Opening::Turn {
                    turn: Box::new(turn),
                    request: Value::Null,
                    queued: false,
                });
            }
            self.take(message).await?;
        }
    }

    /// `runGoalCommand`. A goal turn gets this run's settings, as one Codex starts by itself
    /// reuses the last turn's.
    async fn goal(&mut self, command: GoalCommand) -> Result<Opening, Refused> {
        if let GoalCommand::Set(objective) = &command
            && let Some(refusal) = too_long(objective)
        {
            return Err(Refused::Known(refusal));
        }
        let session = self.session.clone();
        let native = self.native.clone();
        let refused = |method| move |error| Refused::Request(method, error);
        let read = self
            .request("thread/goal/get", json!({"threadId": native}))
            .await?;
        session.note_goal(&native, &read["goal"]);
        let current = session.goals.known(&native).unwrap_or(Value::Null);
        let none = "No goal is set.";
        if command == GoalCommand::Show {
            let reply = if current.is_null() {
                none.to_owned()
            } else {
                describe(&current)
            };
            return Ok(self.reply(Some(&reply)).await);
        }
        session.goals.forget_wake(&native);
        session.goals.drop_load(&native);
        let reply = match &command {
            GoalCommand::Clear => {
                let cleared = session
                    .clear_goal(&native)
                    .await
                    .map_err(refused("thread/goal/clear"))?;
                (!cleared).then_some(none)
            }
            GoalCommand::Pause | GoalCommand::Resume if current.is_null() => Some(none),
            GoalCommand::Pause => {
                session
                    .set_goal(&native, "paused", None)
                    .await
                    .map_err(refused("thread/goal/set"))?;
                None
            }
            GoalCommand::Resume => return self.activate(json!([])).await,
            GoalCommand::Set(objective) => {
                session.goals.set_quiet(&native, true);
                let turn = self.set_goal(objective, !current.is_null()).await;
                if turn.is_err() {
                    session.goals.set_quiet(&native, false);
                    self.show_goal().await;
                }
                return turn;
            }
            GoalCommand::Show => None,
        };
        Ok(self.reply(reply).await)
    }

    async fn set_goal(&mut self, objective: &str, replaces: bool) -> Result<Opening, Refused> {
        let session = self.session.clone();
        if replaces {
            session
                .clear_goal(&self.native)
                .await
                .map_err(|error| Refused::Request("thread/goal/clear", error))?;
        }
        // Paused until T3's turn runs, so Codex cannot start one first.
        session
            .set_goal(&self.native, "paused", Some(objective))
            .await
            .map_err(|error| Refused::Request("thread/goal/set", error))?;
        // A bare objective gets echoed back, and "start this goal" gets a create_goal call that
        // Codex rejects because the goal exists.
        let input = self.input(&format!(
            "This thread's goal is already set. Do not call create_goal. Start working on it now: {objective}"
        ))?;
        self.activate(input).await
    }

    /// `activateGoal`: the first turn, whose paused goal starts once it runs.
    async fn activate(&mut self, input: Value) -> Result<Opening, Refused> {
        let session = self.session.clone();
        let native = self.native.clone();
        session.goals.begin_activation(&native);
        let before = session.goals.known(&native);
        self.apply_name().await;
        let turn = match self.native_turn(input, false).await {
            Ok(turn) => turn,
            Err(error) => {
                session.goals.end_activation(&native, true);
                self.show_goal().await;
                return Err(error);
            }
        };
        tokio::spawn(async move {
            let activated = session.activate_goal(&native, before).await;
            if let Err(error) = &activated {
                eprintln!("codex: goal not activated: {error}");
            }
            session.goals.end_activation(&native, activated.is_err());
            session.goals.set_quiet(&native, false);
            session.inject(Inbound::Notification {
                method: GOAL_STARTED.to_owned(),
                params: json!({"threadId": native}),
            });
        });
        Ok(turn)
    }

    /// `completeGoalCommandTurn`: the command's answer in a turn of T3's own.
    async fn reply(&mut self, reply: Option<&str>) -> Opening {
        let attempt = str_field(&self.started.attempt, "id").unwrap_or_default();
        let native_turn = format!("goal-command:{attempt}");
        let mut turn = CodexTurn::new(self.context(&native_turn));
        let mut opened = turn.started_event();
        opened.payload["nativeTurnRef"] = Value::Null;
        let mut closed = turn.started_event();
        closed.payload["nativeTurnRef"] = Value::Null;
        closed.payload["startedAt"] = opened.payload["startedAt"].clone();
        closed.payload["status"] = json!("completed");
        closed.payload["completedAt"] = closed.payload["startedAt"].clone();
        let mut events = vec![opened];
        let goal = self.session.goal_update(&self.native);
        events.extend(self.goal_records(goal));
        if let Some(reply) = reply {
            events.extend(turn.write_answer(&native_turn, reply, false));
        }
        events.push(closed);
        Opening::Answered(
            finalize(self.providers.engine(), &self.started, "completed", events).await,
        )
    }

    fn context(&self, native_turn: &str) -> CodexContext {
        CodexContext {
            thread_id: self.start.thread_id.clone(),
            run_id: self.started.run_id.clone(),
            root_node_id: self.started.root_node_id.clone(),
            provider_thread_id: self.started.provider_thread_id.clone(),
            provider_turn_id: codex_adapter::provider_turn_id(native_turn),
            provider_session_id: self.session.provider_session_id.clone(),
            instance_id: self.start.instance_id().to_owned(),
            attempt_id: str_field(&self.started.attempt, "id")
                .unwrap_or_default()
                .to_owned(),
            native_turn_id: native_turn.to_owned(),
            provider_turn_ordinal: self.start.provider_turn_ordinal,
            model: self.start.model().to_owned(),
            child: false,
        }
    }

    /// `turn/start`, given up when Stop ends the run before Codex answers. The turn Codex may
    /// still start for it is interrupted as soon as it is known.
    async fn start_unless_stopped(&self, request: Value) -> Result<Value, Refused> {
        let client = self.client();
        let mut answer = tokio::spawn(async move {
            tokio::time::timeout(DEADLINE, client.request("turn/start", request)).await
        });
        let stopped = super::settled_by_command(self.providers.engine(), &self.started.run_id);
        let answered = tokio::select! {
            answered = &mut answer => answered,
            () = stopped => {
                let (client, native) = (self.client(), self.native.clone());
                tokio::spawn(async move {
                    if let Ok(Ok(Ok(late))) = answer.await
                        && let Some(turn) = native_turn_id(&late)
                    {
                        let turn = json!({"threadId": native, "turnId": turn});
                        if let Err(error) = client.request("turn/interrupt", turn).await {
                            eprintln!("codex: a turn that started after Stop was not interrupted: {error}");
                        }
                    }
                });
                return Err(Refused::Other("Stop arrived before Codex started the turn.".to_owned()));
            }
        };
        match answered {
            Ok(Ok(answer)) => answer.map_err(|error| Refused::Request("turn/start", error)),
            _ => Err(Refused::Known(
                "Codex app-server did not answer turn/start within 2 minutes.".to_owned(),
            )),
        }
    }

    /// `startNativeTurn`. `continues` keeps an active goal going for a run a restart cut off.
    async fn native_turn(&mut self, input: Value, continues: bool) -> Result<Opening, Refused> {
        let mut request = self.turn_request().await?;
        self.wait_for_orphan().await?;
        let goal = continues
            .then(|| self.session.goals.known(&self.native))
            .flatten()
            .filter(|goal| goal["status"] == "active");
        request["input"] = match &goal {
            Some(goal) => self.input(&restart_text(
                &self.prompt,
                goal["objective"].as_str().unwrap_or_default(),
            ))?,
            None => input,
        };
        let answer = self.start_unless_stopped(request.clone()).await?;
        let Some(id) = native_turn_id(&answer) else {
            return Err(Refused::Other(
                "Codex turn/start returned no turn id.".to_owned(),
            ));
        };
        if self.session.turn_thread(id).is_some() {
            return Err(Refused::Other(
                "Codex returned a turn belonging to an earlier run. Stop the existing turn before retrying this message.".to_owned(),
            ));
        }
        let mut turn = CodexTurn::new(self.context(id));
        let started_at = &answer["turn"]["startedAt"];
        turn.turn_started_at = codex_adapter::codex_timestamp(started_at.as_i64());
        turn.sent_prompt = request["input"]
            .as_array()
            .is_some_and(|input| !input.is_empty());
        Ok(Opening::Turn {
            turn: Box::new(turn),
            queued: started_at.is_null(),
            request,
        })
    }

    /// `prepareNativeTurn` and `buildCodexTurnStartParams`, without the input.
    async fn turn_request(&mut self) -> Result<Value, Refused> {
        let session = self.session.clone();
        let native = self.native.clone();
        let codex_config = config_read(&session.client(), &json!(self.start.cwd)).await;
        self.reload_when_stale(&codex_config).await?;
        let start = &self.start;
        let model = start.model();
        let (approval, reviewer, mut sandbox) = turn_permissions(&start.runtime_mode);
        if sandbox["type"] == "workspaceWrite" && !start.workspace.extra_roots.is_empty() {
            sandbox["writableRoots"] = json!(start.workspace.extra_roots);
        }
        let mut settings = json!({"model": model});
        let mut params = json!({
            "approvalPolicy": approval,
            "approvalsReviewer": reviewer,
            "cwd": start.cwd,
            "model": model,
            "sandboxPolicy": sandbox,
            "threadId": native,
        });
        if let Some(effort) = &self.effort {
            params["effort"] = json!(effort);
            settings["reasoning_effort"] = json!(effort);
        }
        let mut context = additional_context(
            &self.providers,
            self.mcp.as_ref(),
            model,
            self.effort.as_deref(),
            !session.managed,
        )
        .unwrap_or_default();
        // Its own entry, so the folder list reaches the model without T3 Code's MCP tools too.
        let folders = start.workspace_instructions();
        if !folders.is_empty() {
            context.insert(
                "t3_code_workspace".into(),
                json!({"kind": "application", "value": folders}),
            );
        }
        let notes = super::app_context::of_thread(&self.providers, &start.thread_id).await;
        context.extend(super::app_context::untrusted(&notes, &Value::Null));
        if context.is_empty() {
            lock(&session.contexts).remove(&native);
        } else {
            let context = Value::Object(context);
            lock(&session.contexts).insert(native.clone(), context.clone());
            params["additionalContext"] = context;
        }
        params["summary"] = codex_config["model_reasoning_summary"]
            .as_str()
            .map_or_else(|| json!("auto"), |summary| json!(summary));
        // ChatGPT's connections refuse service tiers.
        let tier = service_tier(Some(&start.run["modelSelection"]));
        if let Some(tier) = tier.filter(|_| !session.managed) {
            params["serviceTier"] = json!(tier);
        }
        if let Some(program) = cyber_access(start, &self.models) {
            params["cyberAccessProgram"] = json!(program);
        }
        params["collaborationMode"] = json!({"mode": start.interaction_mode, "settings": settings});
        Ok(params)
    }

    /// Only a fresh load drops the override of a server the user removed, or changes background
    /// compaction.
    async fn reload_when_stale(&self, codex_config: &Value) -> Result<(), Refused> {
        let session = &self.session;
        let compaction = background_compaction(&self.providers);
        // Without the server list, a reload would lose the user's disabled servers.
        if codex_config.is_null() || !session.is_stale(&self.native, codex_config, compaction) {
            return Ok(());
        }
        session
            .unsubscribe(&self.native)
            .await
            .map_err(|error| Refused::Request("thread/unsubscribe", error))?;
        let params = json!({
            "threadId": self.native,
            "excludeTurns": true,
            "config": thread_config(
                &self.start.thread_id,
                self.effort.as_deref(),
                codex_config,
                self.mcp.as_ref(),
                compaction,
            ),
        });
        session
            .resume_thread(&self.native, params, codex_config, compaction)
            .await
            .map_err(|error| Refused::Request("thread/resume", error))?;
        if let Some(load) = lock(&session.loaded).get_mut(&self.native) {
            load.key = load_key(&self.start);
        }
        Ok(())
    }

    fn run(self, turn: CodexTurn, request: Value, queued: bool) {
        let (interrupt, interrupts) = mpsc::unbounded_channel();
        let (steer_updates, steers) = mpsc::unbounded_channel();
        let active = Arc::new(ActiveTurn {
            thread_id: self.start.thread_id.clone(),
            interrupt,
            pending: Mutex::default(),
            native_thread_id: self.native.clone(),
            native_turn: watch::Sender::new(NativeTurn::Waiting),
            instance_id: turn.ctx.instance_id.clone(),
            model: turn.ctx.model.clone(),
            runtime_mode: self.start.runtime_mode.clone(),
            tier: Mutex::default(),
            steers: Mutex::default(),
            steer_updates,
        });
        self.session
            .end_approvals(&self.native, &self.start.runtime_mode);
        lock(&self.session.turns).insert(turn.ctx.provider_turn_id.clone(), active.clone());
        // Delegated threads share this session but have no one typing, so they never sample.
        let suggest = !self.start.delegated
            && read_settings(&self.providers.engine().config.settings_path())
                .get("promptSuggestionsEnabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
        let run = Run {
            compacts: request.is_null(),
            queued,
            providers: self.providers,
            session: self.session,
            active,
            inbound: self.route,
            backlog: self.backlog,
            interrupts,
            steer_updates: steers,
            turn,
            started: self.started,
            native: self.native,
            suggest,
            request,
        };
        tokio::spawn(run.run());
    }
}

/// `codexCyberAccess`: a chosen program goes as is, so Codex rejects one the model lacks visibly.
/// Codex keeps none per thread, so every turn carries it.
fn cyber_access(start: &RunStartContext, models: &[Value]) -> Option<String> {
    let descriptor = models
        .iter()
        .find(|candidate| candidate["slug"] == start.model())?["capabilities"]["optionDescriptors"]
        .as_array()?
        .iter()
        .find(|descriptor| descriptor["id"] == "cyberAccessProgram")
        .filter(|descriptor| descriptor["type"] == "select")?;
    [
        start.model_option("cyberAccessProgram"),
        Some(&descriptor["currentValue"]),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find(|program| matches!(*program, "standard" | "daybreakBlue" | "daybreakRed"))
    .map(str::to_owned)
}

pub(super) fn background_compaction(providers: &Providers) -> bool {
    read_settings(&providers.engine().config.settings_path())
        .get("backgroundCompactionEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// The `provider-turn.start` effect for a Codex run.
pub(crate) async fn start_turn(
    providers: &Arc<Providers>,
    mut start: RunStartContext,
    run_id: &str,
) -> Result<(), ProviderError> {
    let instance_id = start.instance_id().to_owned();
    let model = start.model().to_owned();
    let session = open_session(
        providers,
        &start.thread_id,
        &instance_id,
        &start.cwd,
        &model,
    )
    .await
    .map_err(|error| {
        let id = super::session_id_for("codex", &instance_id, "");
        super::open_failure("codex", &id, error)
    })?;
    let client = session.client();
    let compaction = background_compaction(providers);
    let models = cached_models(providers, &instance_id);
    let effort = reasoning_effort(&start, &models);

    let recorded = start.provider_thread["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(str::to_owned);
    let attached = {
        let mut bound = lock(&session.bound);
        let attached = !bound.contains(&start.thread_id);
        if attached {
            bound.push(start.thread_id.clone());
        }
        attached
    };
    let write = |events: Vec<Event>| async {
        write_by_thread(providers.engine(), events)
            .await
            .map_err(|error| failed(error.to_string()))
    };
    if attached && let Some((credential, _)) = start.prepare_mcp(providers, false).await {
        let lease = providers.mcp.hold(&credential);
        lock(&session.mcp).insert(start.thread_id.clone(), lease);
    }
    providers.mcp.approvals.shows(&instance_id);
    let mcp = providers.mcp.read(&start.thread_id);
    if attached {
        let payload = lock(&session.payload).clone();
        write(vec![
            Event::new(
                &start.thread_id,
                "provider-session.attached",
                &now_iso(),
                payload,
            )
            .driver(Some("codex"))
            .instance(Some(&instance_id)),
        ])
        .await?;
    }
    let (route_tx, route) = mpsc::unbounded_channel();
    let load_key = load_key(&start);
    // A fork's first run forks the source's Codex thread (`loadProviderThread`).
    let mut forked = None;
    if recorded.is_none()
        && let Some(fork) = start.native_fork.clone()
    {
        let attempt = if fork.eligible {
            Some(
                fork_native_thread(
                    &session,
                    &start,
                    &fork,
                    &model,
                    effort.as_deref(),
                    mcp.as_ref(),
                    compaction,
                )
                .await,
            )
        } else {
            None
        };
        match attempt {
            Some(Ok(native)) => forked = Some((fork, native)),
            Some(Err(error)) => {
                // `ProviderAdapterForkThreadError` wraps the cause, so the notice names the thread.
                let failure = format!(
                    "Failed to fork codex provider thread {}.",
                    str_field(&fork.source_provider_thread, "id").unwrap_or_default()
                );
                if start.will_retry {
                    return Err(failed(format!("{failure} {error}")));
                }
                eprintln!("provider: Starting a native fork in a fresh native session: {error}");
                providers
                    .native_fork_fallback(&mut start, &fork, Some(failure))
                    .await?;
            }
            None => {
                providers
                    .native_fork_fallback(&mut start, &fork, None)
                    .await?;
            }
        }
    }
    let native_thread_id = match recorded {
        _ if forked.is_some() => forked
            .as_ref()
            .map(|(_, native)| native.clone())
            .unwrap_or_default(),
        Some(native)
            if lock(&session.loaded)
                .get(&native)
                .is_some_and(|load| load.key == load_key) =>
        {
            native
        }
        Some(native) => {
            let codex_config = config_read(&client, &json!(start.cwd)).await;
            let mut params = json!({
                "threadId": native,
                "excludeTurns": true,
                "config": thread_config(&start.thread_id, effort.as_deref(), &codex_config, mcp.as_ref(), compaction),
                "cwd": start.cwd,
                "model": model,
            });
            // Codex continues an active goal on load with the thread's last permissions, so a
            // restart continuation loads with the run's (`codexLoadPermissions`).
            if start.run.get("restartContinuationOfRunId").is_some() {
                let (approval, reviewer, sandbox) = turn_permissions(&start.runtime_mode);
                params["approvalsReviewer"] = json!(reviewer);
                params["approvalPolicy"] = approval;
                // A load takes a sandbox mode only; anything short of full access loads read-only.
                params["sandbox"] = json!(if sandbox["type"] == "dangerFullAccess" {
                    "danger-full-access"
                } else {
                    "read-only"
                });
            }
            {
                let mut phase = lock(&session.phase);
                phase
                    .app_by_native
                    .insert(native.clone(), start.thread_id.clone());
                phase.resuming.push(start.thread_id.clone());
            }
            write(session.report_phase()).await?;
            // Codex can go on with an active goal as soon as it has the thread.
            lock(&session.routes).insert(native.clone(), route_tx.clone());
            session
                .goals
                .remember(&native, &start.thread_id, &start.provider_thread);
            let restarted = start.run["restartContinuationOfRunId"].is_string();
            session
                .goals
                .begin_load(&native, restarted.then_some(run_id));
            let resumed = session
                .resume_thread(&native, params, &codex_config, compaction)
                .await;
            session.goals.end_load(&native, resumed.is_ok());
            lock(&session.phase)
                .resuming
                .retain(|thread| *thread != start.thread_id);
            write(session.report_phase()).await?;
            if let Err(error) = resumed {
                lock(&session.routes).remove(&native);
                return Err(match error {
                    // Another client is still writing to the thread: a fresh one would split it.
                    AcpError::Rpc {
                        code: -32600,
                        message,
                        ..
                    } if message.contains("already has an active writer") => {
                        ProviderError::ThreadLoad(THREAD_IN_USE.to_owned())
                    }
                    error => start.load_failure(load_error(&client, error).await),
                });
            }
            let goal = session.goal_update(&native);
            if let Some(event) = goal.last() {
                start.provider_thread["goal"] = event.payload["goal"].clone();
            }
            write(goal).await?;
            native
        }
        None => {
            let codex_config = config_read(&client, &json!(start.cwd)).await;
            let result = client
                .request(
                    "thread/start",
                    json!({
                        "config": thread_config(&start.thread_id, effort.as_deref(), &codex_config, mcp.as_ref(), compaction),
                        "cwd": start.cwd,
                        "model": model,
                        "threadSource": if start.subagent { "subagent" } else { "user" },
                    }),
                )
                .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    return Err(ProviderError::ThreadLoad(load_error(&client, error).await));
                }
            };
            let native = str_field(&result["thread"], "id")
                .ok_or_else(|| failed("Codex thread/start returned no thread id."))?
                .to_owned();
            lock(&session.phase)
                .app_by_native
                .insert(native.clone(), start.thread_id.clone());
            session.record_load(&native, &codex_config, compaction);
            write(session.report_phase()).await?;
            native
        }
    };
    if let Some(load) = lock(&session.loaded).get_mut(&native_thread_id) {
        load.key.clone_from(&load_key);
    }
    lock(&session.routes).insert(native_thread_id.clone(), route_tx);
    *lock(&session.thread_turns)
        .entry(start.thread_id.clone())
        .or_default() += 1;

    // Turn start republishes the session record.
    let payload = lock(&session.payload).clone();
    let mut events = session_events(&start.thread_id, "codex", &instance_id, &payload, false);
    let handoffs = providers
        .prepare_handoffs(&start, &native_thread_id, true, true)
        .await?;
    let fresh = start.provider_thread["nativeThreadRef"].is_null();
    let (started, begun) = begin_run(
        &start,
        run_id,
        "codex",
        &session.provider_session_id,
        &native_thread_id,
        |thread| {
            // Codex threads carry no adapter metadata (`withAdapterNativeMetadata`); a new one's
            // record has no such field at all.
            if fresh {
                if let Some(fields) = thread.as_object_mut() {
                    fields.remove("nativeMetadata");
                }
            } else if thread.get("nativeMetadata").is_none() {
                thread["nativeMetadata"] = Value::Null;
            }
            handoffs.shape_running_thread(&start, thread, true);
        },
    );
    let mut begun = begun;
    if let Some((fork, _)) = &forked {
        begun.insert(1, fork.consumed_event(&start, &started.provider_thread));
    }
    events.extend(begun);
    handoffs.place_recovery_item(&start, run_id, &mut events);
    providers
        .engine()
        .write(events, Vec::new())
        .await
        .map_err(|error| failed(error.to_string()))?;
    // History goes in natively (`thread/inject_items`); an app-server without it takes it inline.
    let mut prompt = handoffs.framed(&start.text);
    let mut inline = false;
    if let Some(items) = handoffs.injected_items() {
        write(handoffs.marked(&start, run_id, "pending")).await?;
        match client
            .request(
                "thread/inject_items",
                json!({"threadId": native_thread_id, "items": items}),
            )
            .await
        {
            Ok(_) => write(handoffs.marked(&start, run_id, "injected")).await?,
            Err(AcpError::Rpc { code: -32601, .. }) => {
                prompt = handoffs.prompt(&start.text);
                inline = true;
            }
            Err(error) => {
                let events = finalize(providers.engine(), &started, "failed", Vec::new()).await;
                let _ = providers.engine().write(events, Vec::new()).await;
                return Err(error.into());
            }
        }
    }

    let resumes = handoffs.resumes_natively(&start, inline);
    // A fork reaches its first turn without being started or resumed.
    if forked.is_some() {
        lock(&session.phase)
            .app_by_native
            .insert(native_thread_id.clone(), start.thread_id.clone());
        write(session.report_phase()).await?;
    }
    session.goals.begin_run(
        &native_thread_id,
        &started.thread_id,
        &started.provider_thread,
    );
    Starting {
        providers: providers.clone(),
        session,
        start,
        started,
        native: native_thread_id,
        route,
        backlog: VecDeque::new(),
        models,
        effort,
        mcp,
        handoffs,
        inline,
        prompt,
        resumes,
    }
    .open()
    .await;
    Ok(())
}

/// `CodexAdapterV2.forkThread`: the forked Codex thread's id.
async fn fork_native_thread(
    session: &CodexSession,
    start: &RunStartContext,
    fork: &super::native_fork::NativeFork,
    model: &str,
    effort: Option<&str>,
    mcp: Option<&McpProviderSessionConfig>,
    compaction: bool,
) -> Result<String, ProviderError> {
    let source = &fork.source_provider_thread;
    let Some(source_native) = str_field(&source["nativeThreadRef"], "nativeId") else {
        return Err(failed(format!(
            "Provider thread {} is missing a native Codex thread id.",
            str_field(source, "id").unwrap_or_default()
        )));
    };
    let (last_turn, rollback) = super::codex_rewind::fork_boundary(&super::codex_rewind::Fork {
        source_provider_thread: source,
        source_provider_turns: &fork.source_provider_turns,
        provider_turn_id: fork.provider_turn_id.as_deref(),
    })?;
    let client = &session.client();
    let codex_config = config_read(client, &json!(start.cwd)).await;
    let mut params = json!({"threadId": source_native, "excludeTurns": true});
    if let Some(last_turn) = last_turn {
        params["lastTurnId"] = json!(last_turn);
    }
    params["cwd"] = json!(start.cwd);
    params["model"] = json!(model);
    params["config"] = Value::Object(thread_config(
        &start.thread_id,
        effort,
        &codex_config,
        mcp,
        compaction,
    ));
    let thread = super::codex_rewind::fork_thread(
        client,
        params,
        rollback,
        fork.provider_turn_id.as_deref(),
    )
    .await?;
    let native = str_field(&thread, "id")
        .ok_or_else(|| failed("Codex thread/fork returned no thread id."))?;
    session.record_load(native, &codex_config, compaction);
    Ok(native.to_owned())
}

/// `providerThreadLoadKey`: a loaded thread loads again when any of these changed. Effort goes with
/// each turn instead.
fn load_key(start: &RunStartContext) -> String {
    let mut selection = start.run["modelSelection"].clone();
    if let Some(options) = selection.get_mut("options").and_then(Value::as_array_mut) {
        options.retain(|option| option["id"] != "reasoningEffort");
        if options.is_empty()
            && let Some(selection) = selection.as_object_mut()
        {
            selection.remove("options");
        }
    }
    json!([
        selection,
        start.runtime_mode,
        start.interaction_mode,
        start.cwd,
        start.workspace_instructions(),
        start.workspace.extra_roots
    ])
    .to_string()
}

const THREAD_IN_USE: &str = "This conversation is open in another Codex client, such as the Codex app, the Codex CLI, or an IDE extension. Codex lets one client write to a conversation at a time. Quit that client, then send your message again.";

/// Codex's managed requirements refused the thread's access mode, in T3's own words.
fn access_refusal(message: &str) -> Option<String> {
    static ACCESS: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"invalid value for `(approval_policy|sandbox_mode)`: `([A-Za-z]{1,32})(?:\([^`]{0,512}\)| \{[^`]{0,512}\})?` is not in the allowed set ")
            .expect("a valid built-in pattern")
    });
    static PROFILE: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"managed requirements do not allow `(:?[A-Za-z][A-Za-z0-9_-]{0,63})`")
            .expect("a valid built-in pattern")
    });
    if let Some(access) = ACCESS.captures(message) {
        return Some(format!(
            "Codex's managed requirements do not allow `{}` `{}`, which this thread's access mode uses. Switch the thread to an access mode the policy allows.",
            &access[1], &access[2]
        ));
    }
    PROFILE.captures(message).map(|profile| {
        format!(
            "Codex's managed requirements do not allow the `{}` permission profile, which this thread's access mode uses. Switch the thread to an access mode the policy allows.",
            &profile[1]
        )
    })
}

/// What a thread that did not load shows: T3's own words where it has them, else Codex's.
async fn load_error(client: &AcpClient, error: AcpError) -> String {
    match error {
        AcpError::Closed => format!("The {}", client.exit_reason().await),
        AcpError::Rpc { message, .. } => access_refusal(&message).unwrap_or(message),
        error => error.to_string(),
    }
}

/// The Codex config a thread runs with, or `null` when it cannot be read.
pub(super) async fn config_read(client: &AcpClient, cwd: &Value) -> Value {
    client
        .request("config/read", json!({"cwd": cwd, "includeLayers": false}))
        .await
        .map(|result| result["config"].clone())
        .unwrap_or(Value::Null)
}

/// The models the last status probe found, for default option values.
fn cached_models(providers: &Providers, instance_id: &str) -> Vec<Value> {
    super::status::cached_snapshot(&providers.engine().config.caches_dir(), instance_id)
        .and_then(|snapshot| snapshot["models"].as_array().cloned())
        .unwrap_or_default()
}

/// `codexReasoningEffort`: the selected effort, else the model's catalog default.
fn reasoning_effort(start: &RunStartContext, models: &[Value]) -> Option<String> {
    if let Some(effort) = start
        .model_option("reasoningEffort")
        .and_then(Value::as_str)
    {
        return Some(effort.to_owned());
    }
    let model = start.model();
    models
        .iter()
        .find(|candidate| candidate["slug"] == model)
        .and_then(|candidate| {
            candidate["capabilities"]["optionDescriptors"]
                .as_array()?
                .iter()
                .find(|descriptor| descriptor["id"] == "reasoningEffort")?["currentValue"]
                .as_str()
                .map(str::to_owned)
        })
        .or_else(|| model.contains("astra").then(|| "medium".to_owned()))
}

/// `buildCodexAdditionalContext`: T3's orchestration, runtime and tool notes for a thread that
/// carries T3's MCP server, one entry per section so each stays under Codex's per-entry cap.
fn additional_context(
    providers: &Providers,
    mcp: Option<&McpProviderSessionConfig>,
    model: &str,
    effort: Option<&str>,
    native_subagents: bool,
) -> Option<Map<String, Value>> {
    use super::instructions;
    let mcp = mcp?;
    let has = |capability: &str| mcp.capabilities.iter().any(|c| c == capability);
    let settings = read_settings(&providers.engine().config.settings_path());
    let feedback = settings
        .get("agentFeedback")
        .and_then(|feedback| feedback.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("off");
    let mut context = Map::new();
    for (index, section) in instructions::orchestration_sections(native_subagents, true)
        .into_iter()
        .enumerate()
    {
        context.insert(
            format!("t3_code_orchestration_{:02}", index + 1),
            json!({"kind": "application", "value": section}),
        );
    }
    context.insert(
        "t3_code_runtime".into(),
        json!({"kind": "application", "value": instructions::runtime_instructions(
        &instructions::RuntimeInstructions {
            harness: "Codex",
            agent_feedback: feedback,
            model: Some(model),
            model_name: None,
            reasoning_effort: effort,
            pull_request_linking: true,
            workspace: "",
        })}),
    );
    let tools: Vec<String> = [
        has("preview").then(|| instructions::BROWSER_TOOL_INSTRUCTIONS.to_owned()),
        has("device").then(instructions::device_instructions),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !tools.is_empty() {
        context.insert(
            "t3_code_tools".into(),
            json!({"kind": "application", "value": tools.join("\n\n")}),
        );
    }
    Some(context)
}

/// Why a message cannot be sent to Codex.
#[derive(Debug, thiserror::Error)]
pub(super) enum InputError {
    #[error("{0}")]
    Unreadable(String),
    #[error("Turn requires non-empty text or attachments.")]
    Empty,
}

/// `toCodexInput`: the text with attachment paths, each native image as a data URL, and WAV
/// files as local audio when the model takes audio (all of it only within 50 MiB).
pub(super) fn codex_input(
    providers: &Providers,
    attachments: &[Value],
    instance_id: &str,
    model: &str,
    text: &str,
) -> Result<Value, InputError> {
    use super::attachments as files;
    let dir = providers.engine().config.attachments_dir();
    let mut items = Vec::new();
    let text = files::text_with_paths(
        &super::cursor_skills::codex_skill_mention_text(text),
        attachments,
        &dir,
    );
    if !text.is_empty() {
        items.push(json!({"text": text, "type": "text"}));
    }
    let mut send_audio: Option<bool> = None;
    let mut audio_bytes = 0u64;
    for attachment in attachments {
        if files::is_native_image(attachment) {
            let image = files::read_image(&dir, attachment)
                .map_err(|error| InputError::Unreadable(error.detail(true)))?;
            items.push(json!({
                "type": "image",
                "url": format!("data:{};base64,{}", image.mime_type, image.data),
            }));
            continue;
        }
        let name = str_field(attachment, "name").unwrap_or_default();
        if str_field(attachment, "type") != Some("file")
            || crate::host::assets::store::attachment_file_extension(name) != ".wav"
        {
            continue;
        }
        let audio = *send_audio.get_or_insert_with(|| {
            super::status::cached_snapshot(&providers.engine().config.caches_dir(), instance_id)
                .and_then(|snapshot| snapshot["models"].as_array().cloned())
                .is_some_and(|models| {
                    models.iter().any(|candidate| {
                        candidate["slug"] == model && candidate["supportsAudioInput"] == true
                    })
                })
        });
        if !audio {
            continue;
        }
        let Some(path) = files::resolve_path(&dir, attachment) else {
            continue;
        };
        let size = wav_bytes(&path);
        if size == 0 {
            continue;
        }
        audio_bytes += size;
        items.push(json!({"path": path, "type": "localAudio"}));
    }
    // Codex limits each local audio file to 50 MiB. Bound each request to that budget.
    if audio_bytes > 50 * 1024 * 1024 {
        items.retain(|item| item["type"] != "localAudio");
    }
    if items.is_empty() {
        return Err(InputError::Empty);
    }
    Ok(Value::Array(items))
}

/// `wavBytes`: a dragged WAV's size, or 0 when it is not a complete RIFF/WAVE file.
fn wav_bytes(path: &std::path::Path) -> u64 {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return 0;
    };
    let size = file.metadata().map_or(0, |meta| meta.len());
    let mut header = [0u8; 12];
    if size <= 44 || file.read_exact(&mut header).is_err() {
        return 0;
    }
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WAVE" {
        return 0;
    }
    // Streaming encoders can leave the RIFF length unknown.
    let length = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if length == u32::MAX || u64::from(length) + 8 <= size {
        size
    } else {
        0
    }
}
