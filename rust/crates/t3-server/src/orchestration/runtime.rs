//! The orchestration service the RPC layer calls: launch a thread, dispatch a command, mutate
//! projects. Commands on one thread are serialized; their effects run on the worker.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use t3_protocol::commands::{Command, DispatchMode, ThreadLaunch, WorkspaceStrategy};

use super::commands;
use super::engine::{CommitError, Engine, OwnedCommand, Plan, Published, Refusal};
use super::queue_hold::Trigger;
use super::queued_start::QueueStep;
use super::sink::Effect;
use super::thread::read_thread_snapshot;
use super::{ids, mutations, parse_payload, recovery, str_field, worker};
use crate::config::ServerConfig;
use crate::persistence::Db;
use crate::provider::LiveSessions;
use crate::provider::Providers;
use crate::provider::continuations::{Announced, Offer};
use crate::schema::under;
use crate::server_config::read_settings;
use crate::time::now_iso;

pub struct Orchestrator {
    pub engine: Arc<Engine>,
    pub providers: Arc<Providers>,
    /// The server around it, once started.
    host: tokio::sync::SetOnce<std::sync::Weak<crate::AppState>>,
}

/// The run a message started.
fn run_of_message(connection: &Connection, message_id: &str) -> rusqlite::Result<Option<Value>> {
    let run = connection
        .query_row(
            "SELECT run.payload_json FROM orchestration_v2_projection_messages AS message
             JOIN orchestration_v2_projection_runs AS run ON run.thread_id = message.thread_id
             WHERE message.message_id = ?1
               AND json_extract(run.payload_json, '$.userMessageId') = ?1",
            [message_id],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    run.as_deref().map(parse_payload).transpose()
}

pub struct Launched {
    pub thread_id: String,
    pub projection: Value,
    pub resumed: bool,
    pub sequence: i64,
}

impl Orchestrator {
    pub fn new(db: Arc<Db>, config: ServerConfig) -> Arc<Self> {
        let engine = Arc::new(Engine::new(db, config));
        let providers = Arc::new(Providers::new(engine.clone()));
        Arc::new(Self {
            providers,
            engine,
            host: tokio::sync::SetOnce::new(),
        })
    }

    pub fn attach(&self, state: &crate::SharedState) {
        // Only `serve` attaches, once.
        let _ = self.host.set(Arc::downgrade(state));
    }

    /// The server's state, waiting for it to start; none while it shuts down.
    pub async fn host(&self) -> Option<crate::SharedState> {
        self.host.wait().await.upgrade()
    }

    /// Retires work the previous process left mid-flight, then starts the effect worker.
    pub async fn start(self: &Arc<Self>) -> rusqlite::Result<()> {
        self.providers.start_checks();
        self.reconcile(recovery::Trigger::Startup).await?;
        self.recover_delegated_tasks().await;
        self.recover_unread_steers().await;
        // Subscribed before the worker commits anything a reaction must see.
        let updates = self.engine.subscribe();
        tokio::spawn(worker::run(self.clone()));
        tokio::spawn(self.clone().react_to_delegation(updates));
        tokio::spawn(self.clone().recover_limited_threads());
        if let Some(mut requests) = self.providers.continuations.take_receiver() {
            let orchestrator = self.clone();
            tokio::spawn(async move {
                // One can wait on its parent's lock, so only its own thread's later ones follow it.
                let mut threads: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
                while let Some((offer, announced)) = requests.recv().await {
                    threads.retain(|_, last| !last.is_finished());
                    let thread = str_field(&offer.command, "threadId").unwrap_or_default();
                    let thread = thread.to_owned();
                    let before = threads.remove(&thread);
                    let orchestrator = orchestrator.clone();
                    let handled = tokio::spawn(async move {
                        if let Some(before) = before {
                            let _ = before.await;
                        }
                        orchestrator.continue_thread(offer, announced).await;
                    });
                    threads.insert(thread, handled);
                }
            });
        }
        Ok(())
    }

    /// `ProviderContinuationService.dispatchContinuation`.
    async fn continue_thread(self: Arc<Self>, offer: Offer, announced: Announced) {
        let Offer { command, work } = offer;
        let message_id = command["messageId"].as_str().unwrap_or_default().to_owned();
        let dispatch = Box::pin(self.dispatch_server_json(command));
        let dispatched = match &work {
            Some(work) => match work.dispatch(dispatch).await {
                Some(dispatched) => dispatched,
                None => return,
            },
            None => dispatch.await,
        };
        drop(announced);
        if let Err(error) = &dispatched {
            eprintln!("provider continuation dispatch failed: {error}");
        }
        let Some(work) = work else {
            return;
        };
        if dispatched.is_err() {
            return work.clear().await;
        }
        if !work.clears_unstarted() {
            return;
        }
        // A queued continuation that is cancelled ends without a start, and only this request can
        // let go of the work then.
        let engine = self.engine.clone();
        tokio::spawn(async move {
            let run = |engine: Arc<Engine>, message_id: String| async move {
                let read = engine.read(move |connection| run_of_message(connection, &message_id));
                read.await.ok().flatten()
            };
            let Some(created) = run(engine.clone(), message_id.clone()).await else {
                return;
            };
            let run_id = str_field(&created, "id").unwrap_or_default();
            crate::provider::settled_by_command(&engine, run_id).await;
            let ended = run(engine, message_id).await;
            if ended.is_some_and(|run| run["startedAt"].is_null()) {
                work.clear().await;
            }
        });
    }

    /// `ProviderSessionManager`'s finalizer, then `ProviderRuntimeRecoveryService.reconcile`
    /// with the `shutdown` trigger: processes end, their sessions and approvals are released,
    /// and the runs they left are cancelled.
    pub async fn shutdown(&self) {
        self.engine.stopping.store(true, Ordering::SeqCst);
        let settings = self.effective_settings();
        match self
            .engine
            .read(move |connection| super::restart::prepare_for_shutdown(connection, &settings))
            .await
        {
            Ok(effects) => {
                for effect in effects {
                    if let Err(error) = self.engine.write(Vec::new(), vec![effect]).await {
                        eprintln!("shutdown: failed to prepare a restart continuation: {error}");
                    }
                }
            }
            Err(error) => eprintln!("shutdown: failed to read restart continuations: {error}"),
        }
        let live = self.providers.live_session_ids().await;
        self.providers.shutdown().await;
        match self
            .engine
            .read(move |connection| worker::shutdown_session_events(connection, &live))
            .await
        {
            Ok(events) if !events.is_empty() => {
                if let Err(error) = self.engine.write(events, Vec::new()).await {
                    eprintln!("shutdown: failed to record stopped provider sessions: {error}");
                }
            }
            Ok(_) => {}
            Err(error) => eprintln!("shutdown: failed to read provider sessions: {error}"),
        }
        if let Err(error) = self.reconcile(recovery::Trigger::Shutdown).await {
            eprintln!("shutdown: failed to settle open effects: {error}");
        }
    }

    /// `ProviderRuntimeRecoveryService.reconcile`: one thread after another, each decided after
    /// the one before is stored, then the effects of the ended process.
    async fn reconcile(&self, trigger: recovery::Trigger) -> rusqlite::Result<()> {
        let settings = Arc::new(self.effective_settings());
        let mut stopped = HashMap::new();
        let mut resends = Vec::new();
        for thread_id in self.engine.read(recovery::threads).await? {
            let (id, thread_settings, sessions) =
                (thread_id.clone(), settings.clone(), stopped.clone());
            let decided = self
                .engine
                .read(move |connection| {
                    recovery::reconcile(connection, &id, trigger, &thread_settings, &sessions)
                })
                .await;
            let decided = match decided {
                Ok(decided) => decided,
                Err(error) => {
                    eprintln!(
                        "runtime reconcile ({trigger:?}) of thread {thread_id} failed to read: {error}"
                    );
                    continue;
                }
            };
            if !decided.events.is_empty() {
                let command = OwnedCommand {
                    command_id: decided.command_id,
                    command_type: "provider-runtime.reconcile".into(),
                    thread_id: thread_id.clone(),
                };
                let (events, effects) = (decided.events, decided.effects);
                if let Err(error) = self
                    .engine
                    .command(command, move |_| Ok(Plan { events, effects }))
                    .await
                {
                    eprintln!(
                        "runtime reconcile ({trigger:?}) of thread {thread_id} failed: {error}"
                    );
                    continue;
                }
            }
            resends.extend(decided.resends);
            for session in decided.live_sessions {
                if let Some(id) = str_field(&session, "id").map(str::to_owned) {
                    stopped.entry(id).or_insert(session);
                }
            }
        }
        self.engine
            .write_raw(|connection| Ok((worker::recover(connection)?, None)))
            .await?;
        // After the starts of the old process are retired. A crash before this write leaves the
        // run unstarted, so the next recovery sends it again.
        if !resends.is_empty()
            && let Err(error) = self.engine.write(Vec::new(), resends).await
        {
            eprintln!("runtime reconcile ({trigger:?}) failed to send prompts again: {error}");
        }
        Ok(())
    }

    /// The decoded settings, defaults included, as `ServerSettingsService.getSettings` serves them.
    fn effective_settings(&self) -> Map<String, Value> {
        let config = &self.engine.config;
        crate::host::settings::SettingsStore::new(config.settings_path(), config.secrets_dir())
            .get()
    }

    pub(super) fn settings(&self) -> Map<String, Value> {
        read_settings(&self.engine.config.settings_path())
    }

    /// A No project thread works in a folder of its own, made before the thread exists.
    async fn use_scratch_folder(
        &self,
        launch: &mut ThreadLaunch,
        thread_id: &str,
    ) -> Result<(), CommitError> {
        let (db, project, thread) = (
            self.engine.db.clone(),
            launch.project_id.clone(),
            thread_id.to_owned(),
        );
        let text = launch
            .initial_message
            .as_ref()
            .map_or_else(|| launch.title.clone(), |message| message.text.clone());
        let folder = tokio::task::spawn_blocking(move || {
            crate::workspace::projects::folder_for_thread(&db, project.as_str(), &thread, &text)
        })
        .await
        .map_err(|error| CommitError::Storage(error.to_string()))?
        .map_err(|_| {
            CommitError::Storage(
                "Failed to create the folder for threads without a project.".into(),
            )
        })?;
        if let Some(worktree_path) = folder {
            launch.workspace_strategy = WorkspaceStrategy::ExistingWorktree {
                worktree_path,
                branch: None,
            };
        }
        Ok(())
    }

    /// `orchestration.launchThread`: commit the thread with its first run, answer with the
    /// projection, then prepare the workspace and release the run in the background.
    pub async fn launch(self: &Arc<Self>, launch: ThreadLaunch) -> Result<Launched, CommitError> {
        // `IdAllocator.thread({projectId})` / `.message({threadId, ordinal: 1})`.
        let thread_id = launch.thread_id.clone().unwrap_or_else(|| {
            format!(
                "thread:project:{}:{}",
                ids::enc(launch.project_id.as_str()),
                ids::uuid()
            )
        });
        let lock = self.engine.thread_lock(&thread_id);
        let guard = lock.clone().lock_owned().await;
        let message_id = launch
            .initial_message
            .as_ref()
            .and_then(|message| message.message_id.clone())
            .unwrap_or_else(|| {
                format!(
                    "message:thread:{}:ordinal:1:{}",
                    ids::enc(&thread_id),
                    ids::uuid()
                )
            });
        let settings = self.settings();
        let mut launch = launch;
        let had_receipt = {
            let command_id = launch.command_id.clone();
            self.engine
                .read(move |connection| super::provider_gate::has_receipt(connection, &command_id))
                .await
                .map_err(CommitError::from)?
        };
        if !had_receipt {
            self.refuse_provider(
                Some(launch.project_id.as_str()),
                &launch.model_selection.instance_id,
                launch.initial_message.is_some(),
            )?;
        }
        if !had_receipt && matches!(launch.workspace_strategy, WorkspaceStrategy::Root { .. }) {
            self.use_scratch_folder(&mut launch, &thread_id).await?;
        }
        crate::workspace::folder_sync::sync(&self.engine, launch.project_id.as_str());
        let decided_thread = thread_id.clone();
        let launch_input = launch.clone();
        let created = self
            .engine
            .command(
                OwnedCommand {
                    command_id: launch.command_id.clone(),
                    command_type: "thread.create".into(),
                    thread_id: thread_id.clone(),
                },
                move |connection| {
                    commands::decide_launch(
                        connection,
                        &launch_input,
                        &decided_thread,
                        &message_id,
                        &settings,
                    )
                },
            )
            .await?;
        let resumed = self
            .engine
            .read({
                let command_id = launch.command_id.clone();
                move |connection| {
                    // A replayed launch already moved past its workspace step.
                    connection
                        .query_row(
                            "SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1",
                            [format!("{command_id}:workspace")],
                            |_| Ok(()),
                        )
                        .optional()
                        .map(|row| row.is_some())
                }
            })
            .await
            .map_err(CommitError::from)?;
        let read_id = thread_id.clone();
        let projection = self
            .engine
            .read(move |connection| {
                Ok(read_thread_snapshot(connection, &read_id).map(|s| s.projection))
            })
            .await
            .map_err(CommitError::from)?
            .map_err(|error| CommitError::Storage(error.to_string()))?;
        if launch.initial_message.is_none()
            && matches!(
                launch.workspace_strategy,
                WorkspaceStrategy::Worktree { .. }
            )
        {
            drop(guard);
            // A retry prepares the worktree again while the thread has none, as an interrupted
            // or cancelled setup leaves it; its workspace commands need ids of their own.
            let bound = projection
                .pointer("/thread/worktreePath")
                .is_some_and(|path| !path.is_null());
            if !had_receipt || !bound {
                let strategy = serde_json::to_value(&launch.workspace_strategy)
                    .map_err(|error| CommitError::Storage(error.to_string()))?;
                let command_id = if had_receipt {
                    format!("{}:resume:{}", launch.command_id, ids::uuid())
                } else {
                    launch.command_id.clone()
                };
                let hold = crate::workspace::worktree_setup::hold_workspace(&thread_id);
                let (orchestrator, thread, reservation) =
                    (self.clone(), thread_id.clone(), launch.command_id.clone());
                tokio::spawn(async move {
                    orchestrator
                        .prepare_runless_workspace(
                            &thread,
                            &command_id,
                            &reservation,
                            strategy,
                            hold,
                        )
                        .await;
                });
            }
            return Ok(Launched {
                thread_id,
                projection,
                resumed: resumed || had_receipt,
                sequence: created,
            });
        }
        if launch.initial_message.is_none() {
            drop(guard);
            let id = thread_id.clone();
            let _ = self
                .engine
                .command(
                    OwnedCommand {
                        command_id: format!("{}:workspace", launch.command_id),
                        command_type: "thread.metadata.update".into(),
                        thread_id: thread_id.clone(),
                    },
                    move |connection| commands::decide_bare_workspace(connection, &id),
                )
                .await;
            return Ok(Launched {
                thread_id,
                projection,
                resumed,
                sequence: created,
            });
        }
        let orchestrator = self.clone();
        let release_thread = thread_id.clone();
        let command_id = launch.command_id.clone();
        // A new worktree can take minutes; commands such as Stop must reach the thread meanwhile.
        let holds_thread = !matches!(
            launch.workspace_strategy,
            WorkspaceStrategy::Worktree { .. }
        );
        tokio::spawn(async move {
            let _guard = holds_thread.then_some(guard);
            orchestrator
                .prepare_workspace(&release_thread, &command_id)
                .await;
        });
        Ok(Launched {
            thread_id,
            projection,
            resumed,
            sequence: created,
        })
    }

    /// `orchestration.dispatchCommand`: the turn-flow commands decode into their typed form, the
    /// thread commands are decided from the JSON payload.
    pub async fn dispatch_json(&self, payload: Value) -> Result<i64, CommitError> {
        self.ensure_transcripts(&payload).await?;
        self.refuse_blocked_provider(&payload).await?;
        self.dispatch_json_from(payload, false).await
    }

    /// [`Self::dispatch_json`] for the server's own reactors and services, which may also send
    /// the server-only commands (`OrchestrationV2ServerCommand`) clients cannot.
    pub async fn dispatch_server_json(&self, payload: Value) -> Result<i64, CommitError> {
        self.ensure_transcripts(&payload).await?;
        self.refuse_blocked_provider(&payload).await?;
        self.dispatch_json_from(payload, true).await
    }

    /// `ensureCommandTranscripts`.
    async fn ensure_transcripts(&self, command: &Value) -> rusqlite::Result<()> {
        for thread in super::legacy_import::threads_of_command(command) {
            self.engine.ensure_transcript(&thread).await?;
        }
        Ok(())
    }

    async fn dispatch_json_from(&self, payload: Value, server: bool) -> Result<i64, CommitError> {
        let kind = str_field(&payload, "type").unwrap_or_default().to_owned();
        if matches!(
            kind.as_str(),
            "message.dispatch" | "runtime-request.respond" | "run.interrupt"
        ) {
            let command = serde_json::from_value::<Command>(payload).map_err(|error| {
                CommitError::Invalid(format!(
                    "Expected OrchestrationV2Command, got an undecodable payload: {error}"
                ))
            })?;
            let Command::MessageDispatch(message) = &command else {
                return self.dispatch(command).await;
            };
            let thread_id = message.thread_id.clone();
            // A steer follow-up takes its place first and starts the queue after it commits.
            if message.extra.contains_key("steerFollowUpOfRunId") {
                let sequence = self.dispatch(command).await?;
                self.start_queued_run(&thread_id, None, Trigger::RunEnded)
                    .await;
                return Ok(sequence);
            }
            // The run-end start can lag behind a new send; start the queue first.
            self.start_next_queued_run(&thread_id).await;
            return self.dispatch(command).await;
        }
        if !(server && SERVER_COMMANDS.contains(&kind.as_str())) {
            validate(&payload)?;
        }
        let thread_id = if kind == "thread.fork" || kind == "thread.merge_back" {
            str_field(&payload, "targetThreadId")
        } else if kind.starts_with("delegated_task.") || kind == "thread.created.record" {
            str_field(&payload, "parentThreadId")
        } else {
            str_field(&payload, "threadId")
        }
        .unwrap_or_default()
        .to_owned();
        let lock = self.engine.thread_lock(&thread_id);
        let _guard = lock.lock().await;
        let cascade = if matches!(
            kind.as_str(),
            "thread.delete" | "thread.archive" | "thread.unarchive"
        ) {
            let id = thread_id.clone();
            let deletes = kind == "thread.delete";
            self.engine
                .read(move |connection| {
                    if deletes {
                        mutations::live_deletion_cascade(connection, &id)
                    } else {
                        mutations::live_side_chats(connection, &id)
                    }
                })
                .await?
        } else {
            Vec::new()
        };
        let mut cascade_guards = Vec::new();
        for side_chat in &cascade {
            cascade_guards.push(self.engine.thread_lock(side_chat).lock_owned().await);
        }
        let settings = self.settings();
        let continuation = (kind == "thread.metadata.update")
            .then(|| metadata_update_continuation(&payload))
            .flatten();
        let wakes = matches!(
            kind.as_str(),
            "thread.pull-request-watch.sync" | "link_request.record"
        ) && payload.get("wake").is_some();
        let live = if matches!(
            kind.as_str(),
            "queued-message.promote-to-steer" | "thread.stop"
        ) || continuation.is_some()
            || wakes
        {
            self.providers.live_sessions(&thread_id).await
        } else {
            LiveSessions::default()
        };
        let busy = if MUTATIONS.contains(&kind.as_str()) {
            self.providers.busy_session_ids(&thread_id).await
        } else {
            Vec::new()
        };
        let owned = OwnedCommand {
            command_id: str_field(&payload, "commandId")
                .unwrap_or_default()
                .to_owned(),
            command_type: kind.clone(),
            thread_id: thread_id.clone(),
        };
        let decided_thread = thread_id.clone();
        let selected_run = (kind == "queued-run.start")
            .then(|| str_field(&payload, "runId").map(str::to_owned))
            .flatten();
        let releases_queue = kind == "thread.handoff.update"
            && payload["expected"] == "pending"
            && (payload["handoff"].is_null() || payload["handoff"]["state"] == "failed");
        let offers_after_acknowledgement = kind == "delegated_task.completion-delivery.acknowledge"
            && payload["observedByRunId"].is_null();
        let sequence = self
            .engine
            .command(owned, move |connection| {
                let cmd = mutations::Cmd::new(&payload, &decided_thread);
                let now = now_iso();
                let plan = match cmd.kind {
                    "thread.visit" => mutations::decide_visit(connection, &cmd, &now),
                    "thread.user-input.dismiss" => {
                        mutations::decide_dismiss(connection, &cmd, &now)
                    }
                    "thread.delete" => mutations::decide_delete(connection, &cmd, &cascade, &now),
                    "thread.auto-settle" => {
                        mutations::decide_auto_settle(connection, &cmd, &settings, &now)
                    }
                    "thread.fork" => mutations::decide_fork(connection, &cmd, &settings, &now),
                    "thread.merge_back" => mutations::decide_merge_back(connection, &cmd, &now),
                    "checkpoint.rollback" => mutations::decide_rollback(connection, &cmd, &now),
                    "queued-run.cancel" => mutations::decide_queued_cancel(connection, &cmd, &now),
                    "queued-run.edit" => {
                        mutations::decide_queued_edit(connection, &cmd, &settings, &now)
                    }
                    "queue.resume" | "queued-run.start" => {
                        mutations::decide_queue_resume(connection, &cmd, &now)
                    }
                    "thread.project.adopt-folder" => {
                        mutations::decide_adopt_folder(connection, &cmd, &now)
                    }
                    "thread.stop" => commands::decide_thread_stop(
                        connection,
                        cmd.id,
                        cmd.thread_id,
                        cmd.str("reason"),
                        cmd.bool("stopDelegatedTasks"),
                        &live.ids.iter().cloned().collect(),
                    ),
                    "queued-message.promote-to-steer" => super::steer::decide_promote(
                        connection,
                        cmd.id,
                        cmd.thread_id,
                        cmd.str("queuedRunId").unwrap_or_default(),
                        cmd.str("targetRunId").unwrap_or_default(),
                        &live,
                        &settings,
                    )
                    .map(|(events, effects)| Plan { events, effects }),
                    "queued-run.reorder" => {
                        mutations::decide_queued_reorder(connection, &cmd, &now)
                    }
                    "thread.create" => {
                        super::created::decide_thread_create(connection, cmd.value, &settings)
                    }
                    "thread.created.record" => {
                        super::created::decide_created_thread_record(connection, cmd.value)
                    }
                    "delegated_task.request" => {
                        super::delegation::decide_request(connection, cmd.value, &settings)
                    }
                    "delegated_task.completion-delivery.acknowledge"
                    | "delegated_task.completion-delivery.dispose" => {
                        super::delivery::decide_resolution(connection, cmd.value, &now)
                    }
                    "delegated_task.remote.request" => {
                        super::remote_task::decide_request(connection, cmd.value)
                    }
                    "delegated_task.remote.start" => {
                        super::remote_task::decide_start(connection, cmd.value)
                    }
                    "delegated_task.remote.complete" => {
                        super::remote_task::decide_complete(connection, cmd.value)
                    }
                    "delegated_task.remote.stop" => {
                        super::remote_task::decide_stop(connection, cmd.value)
                    }
                    "notification.delivery.accept" => super::delivery::decide_accept(
                        connection,
                        cmd.thread_id,
                        cmd.str("messageId").unwrap_or_default(),
                        &now,
                    ),
                    "delegated_task.wake-policy" => {
                        super::delivery::decide_wake_policy(connection, cmd.value, &now)
                    }
                    "feedback_request.record" => {
                        super::feedback_request::decide_record(connection, cmd.value, &now)
                    }
                    "handoff_request.record" => {
                        super::handoff_request::decide_record(connection, cmd.value, &now)
                    }
                    "thread.handoff.update" => super::thread_move::decide_update(
                        connection,
                        cmd.value,
                        cmd.thread_id,
                        &now,
                    ),
                    "thread.link-origin.adopt" => {
                        super::thread_move::decide_adopt(connection, cmd.thread_id, &now)
                    }
                    "link_request.record" => super::link_request::decide_record(
                        connection, cmd.value, &now, &live, &settings,
                    ),
                    "secret_request.record" => {
                        super::secret_request::decide_record(connection, cmd.value, &now)
                    }
                    kind if super::guest_share::COMMANDS.contains(&kind) => {
                        super::guest_share::decide(
                            connection,
                            cmd.id,
                            cmd.thread_id,
                            cmd.value,
                            &now,
                        )
                    }
                    "prepared-run.retry" => commands::decide_prepared_retry(
                        connection,
                        cmd.thread_id,
                        cmd.str("runId").unwrap_or_default(),
                    ),
                    "thread.metadata.update" if continuation.is_some() => {
                        // The follow-up is queued in the same commit, so the workspace change
                        // cannot settle the thread before the message exists.
                        let mut plan = mutations::decide_thread_mutation_with(
                            connection, &cmd, &settings, &now, &busy,
                        )?;
                        if let Some(message) = &continuation {
                            let before = mutations::load_thread(connection, cmd.thread_id)?;
                            let queued = commands::decide_message_dispatch(
                                connection, message, &live, &settings,
                            )?;
                            plan.append_over(queued, &before);
                        }
                        Ok(plan)
                    }
                    "thread.pull-request-watch.sync" => {
                        super::pr_watch::decide_sync(connection, &cmd, &now, &live, &settings)
                    }
                    "thread.pull-request.sync" => {
                        super::pr_watch::decide_branch_sync(connection, &cmd, &now)
                    }
                    kind if super::pr_watch::COMMANDS.contains(&kind) => {
                        super::pr_watch::decide(connection, &cmd, &now)
                    }
                    "thread.archive" | "thread.unarchive" => mutations::decide_archive(
                        connection, &cmd, &cascade, &settings, &now, &busy,
                    ),
                    kind if MUTATIONS.contains(&kind) => mutations::decide_thread_mutation_with(
                        connection, &cmd, &settings, &now, &busy,
                    ),
                    other => Err(Refusal(format!(
                        "{other} is not supported by this server yet."
                    ))),
                }?;
                let unused_delete =
                    cmd.kind == "thread.delete" && cmd.value["onlyIfUnused"] == json!(true);
                let unobserved_acknowledgement = cmd.kind
                    == "delegated_task.completion-delivery.acknowledge"
                    && cmd.value["observedByRunId"].is_null();
                if plan.events.is_empty()
                    && !unused_delete
                    && !unobserved_acknowledgement
                    && !mutations::MAY_BE_EMPTY.contains(&cmd.kind)
                {
                    return Err(Refusal(mutations::NO_EVENTS.into()));
                }
                Ok(plan)
            })
            .await?;
        drop(cascade_guards);
        if kind == "queue.resume"
            || kind == "queued-run.start"
            || releases_queue
            || (kind == "thread.runtime-mode.set"
                && crate::host::managed_policy::runtime_mode_ceiling().is_some())
        {
            drop(_guard);
            let trigger = if kind == "thread.runtime-mode.set" {
                Trigger::Other
            } else {
                Trigger::User
            };
            self.start_queued_run(&thread_id, selected_run.as_deref(), trigger)
                .await;
        } else if matches!(
            kind.as_str(),
            "delegated_task.wake-policy"
                | "delegated_task.remote.complete"
                | "notification.delivery.accept"
                | "queued-message.promote-to-steer"
        ) || offers_after_acknowledgement
        {
            drop(_guard);
            self.offer_wakes(&thread_id).await;
        }
        Ok(sequence)
    }

    /// `ThreadManagementService.submitRunOutput`: the checked value goes to the run that asked
    /// for it. `Err` is the agent-facing rejection, `None` an unavailable store.
    pub async fn submit_output(
        &self,
        thread_id: &str,
        command_id: &str,
        json_text: &str,
    ) -> Result<String, Option<String>> {
        let id = thread_id.to_owned();
        let run = self
            .engine
            .read(move |connection| Ok(super::output::submission_run(connection, &id)))
            .await
            .map_err(|_| None)?
            .map_err(|_| None)?;
        let Some(run) = run else {
            return Err(Some(
                "This turn was not asked for a result. Reply in your message instead.".into(),
            ));
        };
        let value =
            super::output::check(&run["outputSchema"], json_text).map_err(|(problem, cause)| {
                Some(super::output::rejection_text(&problem, cause.as_deref()))
            })?;
        let run_id = str_field(&run, "id").unwrap_or_default().to_owned();
        let lock = self.engine.thread_lock(thread_id);
        let _guard = lock.lock().await;
        let command = json!({"threadId": thread_id, "runId": run_id, "value": value});
        self.engine
            .command(
                OwnedCommand {
                    command_id: command_id.to_owned(),
                    command_type: "run.output.submit".into(),
                    thread_id: thread_id.to_owned(),
                },
                move |connection| super::output::decide_submit(connection, &command, &now_iso()),
            )
            .await
            .map_err(|_| None)?;
        Ok(run_id)
    }

    /// `offerDelegatedCompletionDeliveries`: every reserved wake of the thread's runs.
    pub async fn offer_wakes(&self, thread_id: &str) {
        let id = thread_id.to_owned();
        let runs = self
            .engine
            .read(move |connection| Ok(super::delivery::runs_with_delivery(connection, &id)))
            .await;
        if let Ok(Ok(runs)) = runs {
            for run in runs {
                self.offer_wake(thread_id, &run).await;
            }
        }
    }

    /// `offerDelegatedCompletionDelivery`: the reserved wake message, dispatched once.
    pub async fn offer_wake(&self, thread_id: &str, parent_run_id: &str) {
        let (id, run) = (thread_id.to_owned(), parent_run_id.to_owned());
        let dispatch = self
            .engine
            .read(move |connection| Ok(super::delivery::wake_dispatch(connection, &id, &run)))
            .await;
        if let Ok(Ok(Some(command))) = dispatch
            && let Err(error) = Box::pin(self.dispatch_json_from(command, false)).await
        {
            eprintln!("delegated completion wake on {thread_id} failed: {error}");
        }
    }

    /// `handleRunUpdate`'s delegation reactions: a child's ended run settles its parent's task
    /// (`updateDelegatedParentTask`), and an ended wake settles its delivery.
    async fn react_to_delegation(
        self: Arc<Self>,
        mut updates: tokio::sync::broadcast::Receiver<Arc<Published>>,
    ) {
        // Provider thread to the background tasks its last roster had holding a result.
        let mut holding: HashMap<String, HashSet<String>> = HashMap::new();
        loop {
            let published = match updates.recv().await {
                Ok(published) => published,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            let Published::Thread { thread_id, events } = &*published else {
                continue;
            };
            for stored in events {
                let event = &stored.event;
                let status = str_field(&event.payload, "status").unwrap_or_default();
                let id = str_field(&event.payload, "id").unwrap_or_default();
                match event.kind {
                    "run.updated" if super::delivery::task_terminal_status(status).is_some() => {
                        self.settle_run_wakes(thread_id, id).await;
                        self.finalize_child(thread_id, None, Some(id)).await;
                    }
                    "run.updated"
                        if matches!(status, "queued" | "starting" | "waiting")
                            && event.payload.get("delegatedTaskId").is_some() =>
                    {
                        self.finalize_child(thread_id, None, Some(id)).await;
                    }
                    // A child whose run ended while its own work went on has no result yet, and
                    // no run update follows when that work settles.
                    "subagent.updated" if !super::delivery::work_active(status) => {
                        self.finalize_after_wake(thread_id);
                    }
                    "provider-thread.updated" => {
                        let now = super::delivery::holding_task_ids(&event.payload);
                        let previous = if now.is_empty() {
                            holding.remove(id)
                        } else {
                            holding.insert(id.to_owned(), now.clone())
                        };
                        if previous.is_some_and(|previous| !previous.is_subset(&now)) {
                            self.finalize_after_wake(thread_id);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// The wake that work's end brings continues the child's task, so it is dispatched first.
    fn finalize_after_wake(self: &Arc<Self>, child_id: &str) {
        let (orchestrator, child_id) = (self.clone(), child_id.to_owned());
        tokio::spawn(async move {
            let continuations = &orchestrator.providers.continuations;
            continuations.dispatched(&child_id).await;
            orchestrator.finalize_child(&child_id, None, None).await;
        });
    }

    /// `recoverDelegatedTasks`: results and completion wakes the last process ended before
    /// delivering are delivered now.
    async fn recover_delegated_tasks(&self) {
        let children = self
            .engine
            .read(super::restart::subagent_result_threads)
            .await
            .unwrap_or_else(|error| {
                eprintln!("recovery: failed to read app-owned subagents: {error}");
                Vec::new()
            });
        for child in children {
            self.finalize_child(&child, None, None).await;
        }
        let threads = self
            .engine
            .read(super::restart::delegated_completion_threads)
            .await
            .unwrap_or_else(|error| {
                eprintln!("recovery: failed to read delegated completion deliveries: {error}");
                Vec::new()
            });
        for thread_id in threads {
            let id = thread_id.clone();
            let ended = self
                .engine
                .read(move |connection| super::restart::terminal_delivery_runs(connection, &id))
                .await
                .unwrap_or_default();
            for run_id in ended {
                self.settle_wake(&thread_id, &run_id).await;
            }
            self.offer_wakes(&thread_id).await;
        }
    }

    async fn settle_wake(&self, thread_id: &str, run_id: &str) {
        let lock = self.engine.thread_lock(thread_id);
        let guard = lock.lock().await;
        let (id, run) = (thread_id.to_owned(), run_id.to_owned());
        let settled = self
            .engine
            .read(move |connection| Ok(super::delivery::settle_wake(connection, &id, &run)))
            .await;
        let Ok(Ok(Some((events, offer)))) = settled else {
            return;
        };
        if let Err(error) = self.engine.write(events, Vec::new()).await {
            eprintln!("settling the delegated wake {run_id} failed: {error}");
        }
        drop(guard);
        if let Some(parent_run) = offer {
            self.offer_wake(thread_id, &parent_run).await;
        }
    }

    /// The wakes an ended run carried, once its checkpoint capture settled.
    pub(super) async fn settle_run_wakes(&self, thread_id: &str, run_id: &str) {
        let run = run_id.to_owned();
        let settled = self
            .engine
            .read(move |connection| {
                Ok(match super::delivery::run_by_id(connection, &run) {
                    Ok(Some(run)) => {
                        super::delivery::task_terminal_status(
                            str_field(&run, "status").unwrap_or_default(),
                        )
                        .is_some()
                            && !commands::awaits_capture(connection, &run).unwrap_or(false)
                    }
                    _ => false,
                })
            })
            .await;
        if matches!(settled, Ok(true)) {
            self.settle_wake(thread_id, run_id).await;
            self.reopen_unread_wakes(thread_id, run_id).await;
        }
    }

    /// `reopenUnreadDelegatedSteers`: wakes the ended run took but its provider never read go out
    /// again.
    async fn reopen_unread_wakes(&self, thread_id: &str, run_id: &str) {
        let lock = self.engine.thread_lock(thread_id);
        let guard = lock.lock().await;
        let (id, run) = (thread_id.to_owned(), run_id.to_owned());
        let reopened = self
            .engine
            .read(move |connection| Ok(super::delivery::reopen_unread(connection, &id, &run)))
            .await;
        let reopened = match reopened {
            Ok(Ok(reopened)) => reopened,
            Ok(Err(refusal)) => {
                eprintln!("unread delegated wakes of {run_id} not reopened: {refusal}");
                return;
            }
            Err(error) => {
                eprintln!("unread delegated wakes of {run_id} not read: {error}");
                return;
            }
        };
        if !reopened.events.is_empty()
            && let Err(error) = self.engine.write(reopened.events, Vec::new()).await
        {
            eprintln!("reopening the delegated wakes of {run_id} failed: {error}");
            return;
        }
        drop(guard);
        for parent_run in &reopened.offers {
            self.offer_wake(thread_id, parent_run).await;
        }
    }

    /// `syncDelegatedParentTask`: under the parent's lock, then the finished delegate's session
    /// is released and the parent's wake offered.
    pub(super) async fn finalize_child(
        &self,
        child_id: &str,
        settled_continuation_of: Option<&str>,
        sync_run_id: Option<&str>,
    ) {
        let id = child_id.to_owned();
        let parent = self
            .engine
            .read(move |connection| {
                Ok(mutations::load_thread(connection, &id)
                    .ok()
                    .filter(|thread| thread["lineage"]["relationshipToParent"] == "subagent")
                    .and_then(|thread| {
                        str_field(&thread["lineage"], "parentThreadId").map(str::to_owned)
                    }))
            })
            .await;
        let Ok(Some(parent_id)) = parent else {
            return;
        };
        let lock = self.engine.thread_lock(&parent_id);
        let guard = lock.lock().await;
        let id = child_id.to_owned();
        let finalized = self
            .engine
            .read({
                let settled = settled_continuation_of.map(str::to_owned);
                let sync_run = sync_run_id.map(str::to_owned);
                move |connection| {
                    Ok(super::delivery::finalize(
                        connection,
                        &id,
                        settled.as_deref(),
                        sync_run.as_deref(),
                    ))
                }
            })
            .await;
        let finalized = match finalized {
            Ok(Ok(Some(finalized))) => finalized,
            Ok(Err(refusal)) => {
                eprintln!("delegated task of {child_id} not settled: {refusal}");
                return;
            }
            _ => return,
        };
        if let Err(error) = self.engine.write(finalized.events, Vec::new()).await {
            eprintln!("settling the delegated task of {child_id} failed: {error}");
            return;
        }
        for run in &finalized.released_runs {
            let child_lock = self.engine.thread_lock(child_id);
            let _child = child_lock.lock().await;
            let (id, run) = (child_id.to_owned(), run.clone());
            let releases = self
                .engine
                .read(move |connection| {
                    Ok(super::delivery::release_sessions(connection, &id, &run))
                })
                .await;
            for (command_id, events, effects) in
                releases.ok().and_then(Result::ok).unwrap_or_default()
            {
                // A native subagent that Claude resumed for its own finished background task is in
                // no roster; closing now would kill it mid-turn. The idle wait releases it later.
                let session = effects
                    .iter()
                    .find_map(|effect| str_field(&effect.request, "providerSessionId"));
                if let Some(session) = session
                    && self.providers.runs_background_work(session).await
                {
                    continue;
                }
                let owned = OwnedCommand {
                    command_id,
                    command_type: "provider-session.detach".into(),
                    thread_id: child_id.to_owned(),
                };
                let _ = self
                    .engine
                    .command(owned, move |_| Ok(Plan { events, effects }))
                    .await;
            }
        }
        drop(guard);
        for parent_run in &finalized.offers {
            self.offer_wake(&finalized.parent_thread_id, parent_run)
                .await;
        }
        for request in &finalized.dismissed_questions {
            let dismissed = Box::pin(self.dispatch_server_json(json!({
                "type": "thread.user-input.dismiss",
                "commandId": format!("command:system:delegated-task-question:{request}"),
                "threadId": child_id,
                "requestId": request,
            })))
            .await;
            if let Err(error) = dismissed {
                eprintln!("dismissing the question {request} of {child_id} failed: {error}");
            }
        }
    }

    /// `deliverDeferredSteers`: once a run's provider turn runs, the steers parked on it
    /// (`steerWhenReadyRunId`) are promoted into it.
    pub async fn deliver_deferred_steers(&self, thread_id: &str) {
        let id = thread_id.to_owned();
        let pending = self
            .engine
            .read(move |connection| {
                let runs = mutations::runs(connection, &id).unwrap_or_default();
                let mut out = Vec::new();
                for run in runs
                    .iter()
                    .filter(|run| str_field(run, "status") == Some("running"))
                {
                    let attempt = str_field(run, "activeAttemptId").unwrap_or_default();
                    let running: bool = connection
                        .query_row(
                            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_provider_turns
                             WHERE thread_id = ?1 AND run_attempt_id = ?2 AND status = 'running')",
                            params![id, attempt],
                            |row| row.get(0),
                        )
                        .unwrap_or(false);
                    if !running {
                        continue;
                    }
                    let run_id = str_field(run, "id").unwrap_or_default();
                    let mut parked: Vec<&Value> = runs
                        .iter()
                        .filter(|queued| {
                            str_field(queued, "status") == Some("queued")
                                && str_field(queued, "steerWhenReadyRunId") == Some(run_id)
                        })
                        .collect();
                    parked.sort_by_key(|queued| {
                        queued["queuePosition"]
                            .as_i64()
                            .unwrap_or_else(|| queued["ordinal"].as_i64().unwrap_or_default())
                    });
                    for queued in parked {
                        out.push((
                            str_field(queued, "id").unwrap_or_default().to_owned(),
                            run_id.to_owned(),
                            attempt.to_owned(),
                        ));
                    }
                }
                Ok(out)
            })
            .await
            .unwrap_or_default();
        for (queued, run, attempt) in pending {
            let command = json!({
                "type": "queued-message.promote-to-steer",
                "commandId": format!("command:deferred-steer:{queued}:{run}:{attempt}"),
                "threadId": thread_id,
                "queuedRunId": queued,
                "targetRunId": run,
            });
            if let Err(error) = Box::pin(self.dispatch_json(command)).await {
                eprintln!("deferred steer {queued} into {run} failed: {error}");
            }
        }
    }

    /// `handleRunUpdate`: a run that ended without a checkpoint capture to wait for (failed,
    /// interrupted, cancelled, or completed with its checkpoint) starts the queue at once; a
    /// completed one waits for its capture to settle (the worker starts it then).
    pub fn start_run_end_reactions(self: &Arc<Self>) {
        let mut published = self.engine.subscribe();
        let orchestrator = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let batch = match published.recv().await {
                    Ok(batch) => batch,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                };
                let Published::Thread { thread_id, events } = &*batch else {
                    continue;
                };
                let ended = events.iter().any(|stored| {
                    let payload = &stored.event.payload;
                    stored.event.kind == "run.updated"
                        && match str_field(payload, "status") {
                            Some("failed" | "interrupted" | "cancelled") => true,
                            Some("completed") => !payload["checkpointId"].is_null(),
                            _ => false,
                        }
                });
                if !ended {
                    continue;
                }
                let Some(orchestrator) = orchestrator.upgrade() else {
                    return;
                };
                let thread_id = thread_id.clone();
                tokio::spawn(async move { orchestrator.start_next_queued_run(&thread_id).await });
            }
        });
    }

    /// The run-end reaction: once the thread is idle, its unread steers take their places and the
    /// next queued run starts.
    pub async fn start_next_queued_run(&self, thread_id: &str) {
        self.release_unattended_holds(thread_id).await;
        self.requeue_unread_steers(thread_id).await;
        self.start_queued_run(thread_id, None, Trigger::RunEnded)
            .await;
    }

    /// Steers the last process ended before the provider read them.
    async fn recover_unread_steers(&self) {
        match self.engine.read(super::unread_steers::threads).await {
            Ok(threads) => {
                for thread_id in threads {
                    self.requeue_unread_steers(&thread_id).await;
                    self.start_queued_run(&thread_id, None, Trigger::Other)
                        .await;
                }
            }
            Err(error) => eprintln!("recovery: failed to read unread steers: {error}"),
        }
    }

    async fn requeue_unread_steers(&self, thread_id: &str) {
        let id = thread_id.to_owned();
        let decided = {
            let lock = self.engine.thread_lock(thread_id);
            let _guard = lock.lock().await;
            let decided = self
                .engine
                .read(move |connection| Ok(super::unread_steers::decide(connection, &id)))
                .await;
            match decided {
                Ok(Ok((events, sends))) => {
                    if !events.is_empty()
                        && let Err(error) = self.engine.write(events, Vec::new()).await
                    {
                        eprintln!("ending unread steers of {thread_id} failed: {error}");
                    }
                    sends
                }
                Ok(Err(refusal)) => {
                    eprintln!("unread steers of {thread_id} not read: {refusal}");
                    return;
                }
                Err(error) => {
                    eprintln!("unread steers of {thread_id} not read: {error}");
                    return;
                }
            }
        };
        for send in decided {
            let sent = match serde_json::from_value::<Command>(send) {
                Ok(command) => self.dispatch(command).await.map(|_| ()),
                Err(error) => Err(CommitError::Invalid(error.to_string())),
            };
            if let Err(error) = sent {
                eprintln!("requeueing an unread steer of {thread_id} failed: {error}");
            }
        }
    }

    async fn release_unattended_holds(&self, thread_id: &str) {
        let lock = self.engine.thread_lock(thread_id);
        let _guard = lock.lock().await;
        let id = thread_id.to_owned();
        let released = self
            .engine
            .read(move |connection| Ok(super::queue_hold::release_unattended(connection, &id)))
            .await;
        let written = match released {
            Ok(Ok(events)) if events.is_empty() => return,
            Ok(Ok(events)) => self.engine.write(events, Vec::new()).await.map(|_| ()),
            Ok(Err(refusal)) => Err(CommitError::Refused(refusal)),
            Err(error) => Err(error.into()),
        };
        if let Err(error) = written {
            eprintln!("releasing the held queue of {thread_id} failed: {error}");
        }
    }

    /// `startNextQueuedRun`, optionally for the run `queued-run.start` picked. A hold that lets
    /// buffered wakes through starts the first of them.
    async fn start_queued_run(&self, thread_id: &str, selected: Option<&str>, trigger: Trigger) {
        if self.start_queued_once(thread_id, selected, trigger).await {
            self.start_queued_once(thread_id, None, Trigger::Other)
                .await;
        }
    }

    async fn start_queued_once(
        &self,
        thread_id: &str,
        selected: Option<&str>,
        trigger: Trigger,
    ) -> bool {
        let lock = self.engine.thread_lock(thread_id);
        let _guard = lock.lock().await;
        let id = thread_id.to_owned();
        let selected = selected.map(str::to_owned);
        let settings = self.settings();
        // Waits without a hold: lowering the thread's mode starts the queue again.
        if let Some((_, ceiling)) = crate::host::managed_policy::runtime_mode_ceiling() {
            let probe = id.clone();
            let mode = self
                .engine
                .read(move |connection| {
                    super::sink::read_payload(
                        connection,
                        "orchestration_v2_projection_threads",
                        "thread_id",
                        &probe,
                    )
                })
                .await
                .ok()
                .flatten()
                .and_then(|thread| thread["runtimeMode"].as_str().map(str::to_owned));
            if mode
                .is_some_and(|mode| crate::mcp::tools::access::runtime_mode_above(&mode, ceiling))
            {
                return false;
            }
        }
        let live = self.providers.live_sessions(thread_id).await;
        let decided = self
            .engine
            .read(move |connection| {
                Ok(super::queued_start::decide_start_next_queued(
                    connection,
                    &id,
                    selected.as_deref(),
                    trigger,
                    &settings,
                    &live,
                ))
            })
            .await;
        match decided {
            Ok(Ok(Some(QueueStep {
                events,
                effects,
                wakes_go,
            }))) => match self.engine.write(events, effects).await {
                Ok(_) => return wakes_go,
                Err(error) => eprintln!("starting the queued run of {thread_id} failed: {error}"),
            },
            Ok(Ok(None)) => {}
            Ok(Err(refusal)) => eprintln!("queued run of {thread_id} not started: {refusal}"),
            Err(error) => eprintln!("queued run of {thread_id} not started: {error}"),
        }
        false
    }

    /// `orchestration.dispatchCommand` for the typed turn-flow commands.
    /// `ensureLaunchWorktree`: a launch without a message prepares its worktree with no run to
    /// queue behind, so a message waits for it, outside the thread lock the bind needs, rather
    /// than start in the project's own checkout.
    async fn ensure_launch_worktree(&self, thread_id: &str) -> Result<(), CommitError> {
        use crate::workspace::worktree_setup;
        let worktree_path = |thread_id: String| async move {
            self.engine
                .read(move |connection| {
                    let thread = super::sink::read_payload(
                        connection,
                        "orchestration_v2_projection_threads",
                        "thread_id",
                        &thread_id,
                    )?;
                    let bound = thread
                        .as_ref()
                        .and_then(|thread| str_field(thread, "worktreePath"))
                        .is_some();
                    let active = mutations::runs(connection, &thread_id)
                        .map(|runs| runs.iter().any(mutations::is_active_run))
                        .unwrap_or(false);
                    Ok((bound, active))
                })
                .await
                .unwrap_or((false, false))
        };
        if worktree_setup::workspace_is_held(thread_id) {
            let (bound, active) = worktree_path(thread_id.to_owned()).await;
            if !bound && !active {
                worktree_setup::await_workspace_release(thread_id).await;
            }
        }
        let Some(failure) = worktree_setup::workspace_failure(thread_id) else {
            return Ok(());
        };
        if worktree_path(thread_id.to_owned()).await.0 {
            return Ok(());
        }
        Err(CommitError::Refused(Refusal(format!(
            "This thread's worktree could not be created, so it will not run in the project's own checkout. Launch a new thread to try again. {failure}"
        ))))
    }

    pub async fn dispatch(&self, command: Command) -> Result<i64, CommitError> {
        let (thread_id, command_type) = match &command {
            Command::MessageDispatch(c) => (c.thread_id.clone(), "message.dispatch"),
            Command::RuntimeRequestRespond(c) => (c.thread_id.clone(), "runtime-request.respond"),
            Command::RunInterrupt { thread_id, .. } => (thread_id.clone(), "run.interrupt"),
            Command::ThreadStop { thread_id, .. } => (thread_id.clone(), "thread.stop"),
            Command::ThreadCreate(c) => (c.thread_id.clone(), "thread.create"),
            Command::ThreadUserInputDismiss { thread_id, .. } => {
                (thread_id.clone(), "thread.user-input.dismiss")
            }
            Command::ThreadArchive { thread_id, .. } => (thread_id.clone(), "thread.archive"),
            Command::ThreadVisit { thread_id, .. } => (thread_id.clone(), "thread.visit"),
        };
        if let Command::MessageDispatch(message) = &command
            && matches!(
                message.dispatch_mode,
                DispatchMode::StartImmediately | DispatchMode::QueueAfterActive
            )
        {
            self.ensure_launch_worktree(&thread_id).await?;
        }
        let lock = self.engine.thread_lock(&thread_id);
        let _guard = lock.lock().await;
        let owned = OwnedCommand {
            command_id: command.command_id().to_owned(),
            command_type: command_type.to_owned(),
            thread_id,
        };
        match command {
            Command::MessageDispatch(c) => {
                let live = self.providers.live_sessions(&owned.thread_id).await;
                let settings = self.settings();
                let reserved = Arc::new(AtomicBool::new(false));
                let (reserves, parent) = (reserved.clone(), owned.thread_id.clone());
                let sequence = self
                    .engine
                    .command(owned, move |connection| {
                        let mut c = c;
                        // A guest send: the share marks it sent in the same commit, and the agent
                        // gets the guest's text under their name. Clients cannot claim a guest.
                        let guest_id = c
                            .extra
                            .get("guestMessageId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let mut guest_sent = None;
                        if let Some(guest_id) = guest_id {
                            let thread = mutations::load_thread(connection, c.thread_id.as_str())?;
                            let now = now_iso();
                            let (updated, text, guest) =
                                super::guest_share::decide_send(&thread, &guest_id, &now)?;
                            c.text = text;
                            c.extra.insert(
                                "context".into(),
                                json!({"version": 1, "records": [], "guest": guest}),
                            );
                            guest_sent = Some((updated, now));
                        } else if let Some(context) = c.extra.get_mut("context") {
                            super::guest_share::without_guest_attribution(context);
                        }
                        let mut plan =
                            commands::decide_message_dispatch(connection, &c, &live, &settings)?;
                        if let Some((updated, now)) = guest_sent {
                            for event in &mut plan.events {
                                if event.kind.starts_with("thread.")
                                    && event.payload.get("id") == updated.get("id")
                                {
                                    event.payload["guestShare"] = updated["guestShare"].clone();
                                }
                            }
                            plan.events.insert(
                                0,
                                super::guest_share::send_event(c.thread_id.as_str(), &now, updated),
                            );
                        }
                        let command = serde_json::to_value(&c).map_err(commands::json_error)?;
                        super::delegation::record_subagent_followup(
                            connection,
                            &command,
                            &settings,
                            &mut plan.events,
                        )?;
                        reserves.store(
                            super::delivery::reserves_wake(&plan.events),
                            Ordering::SeqCst,
                        );
                        Ok(plan)
                    })
                    .await?;
                if reserved.load(Ordering::SeqCst) {
                    drop(_guard);
                    self.offer_wakes(&parent).await;
                }
                Ok(sequence)
            }
            Command::RuntimeRequestRespond(c) => {
                self.engine
                    .command(owned, move |connection| {
                        commands::decide_respond(connection, &c)
                    })
                    .await
            }
            Command::RunInterrupt {
                command_id,
                thread_id,
                run_id,
                reason,
                hold_queue,
            } => {
                let live: HashSet<String> = self
                    .providers
                    .live_session_ids()
                    .await
                    .into_iter()
                    .collect();
                self.engine
                    .command(owned, move |connection| {
                        let mut plan = commands::decide_interrupt(
                            connection,
                            &command_id,
                            &thread_id,
                            Some(&run_id),
                            reason.as_deref(),
                            Some(&live),
                            hold_queue == Some(true),
                        )?;
                        // Only the Stop button (`holdQueue`) holds the queue and, after the
                        // interrupt, stops delegated tasks.
                        let stop_tasks = take_delegated_stop(&mut plan);
                        if hold_queue == Some(true) {
                            // Stop still commits when a child cannot be read.
                            let mut events = plan.events.clone();
                            match super::stop_tasks::cancel_idle_orphans(
                                connection,
                                &thread_id,
                                &now_iso(),
                                &mut events,
                            ) {
                                Ok(()) => plan.events = events,
                                Err(error) => eprintln!(
                                    "Stop could not cancel orphaned delegated follow-ups on {thread_id}: {}",
                                    error.0
                                ),
                            }
                            plan.effects.extend(stop_tasks);
                        }
                        Ok(plan)
                    })
                    .await
            }
            Command::ThreadStop {
                command_id,
                thread_id,
                reason,
            } => {
                let live: HashSet<String> = self
                    .providers
                    .live_session_ids()
                    .await
                    .into_iter()
                    .collect();
                self.engine
                    .command(owned, move |connection| {
                        let mut plan = commands::decide_interrupt(
                            connection,
                            &command_id,
                            &thread_id,
                            None,
                            reason.as_deref(),
                            Some(&live),
                            true,
                        )?;
                        // `dispatchThreadStop` interrupts with `holdQueue` and stops delegated
                        // tasks only when the thread owns some.
                        let stop_tasks = take_delegated_stop(&mut plan);
                        if mutations::owns_delegated_tasks(connection, &thread_id)? {
                            plan.effects.extend(stop_tasks);
                        }
                        Ok(plan)
                    })
                    .await
            }
            _ => Err(CommitError::Refused(Refusal(format!(
                "{command_type} is not supported by this server yet."
            )))),
        }
    }

    /// Whether a project command would commit now: not a retry, and not refused.
    pub async fn project_command_commits(&self, mutation: &Value) -> bool {
        let decided = mutation.clone();
        self.engine
            .read(move |connection| plan_project(connection, &decided, &now_iso()))
            .await
            .is_ok_and(|plan| matches!(plan, ProjectPlan::Commit { .. }))
    }

    /// Commits one decided project command (`ProjectService.commit`), its workspace root already
    /// normalized; the project row is read afterwards.
    pub async fn commit_project_mutation(&self, mutation: &Value) -> Result<(), ProjectFailure> {
        let kind = str_field(mutation, "type").unwrap_or_default().to_owned();
        let (Some(project_id), Some(command_id)) = (
            str_field(mutation, "projectId").map(str::to_owned),
            str_field(mutation, "commandId").map(str::to_owned),
        ) else {
            return Err(ProjectFailure::Failed);
        };
        let decided = mutation.clone();
        let row_id = project_id.clone();
        let root = move |connection: &Connection| {
            let row = read_project_row(connection, &row_id)?;
            Ok(row.and_then(|row| str_field(&row, "workspaceRoot").map(str::to_owned)))
        };
        let previous = self.engine.read(root.clone()).await.ok().flatten();
        let moved_from = previous.clone();
        let refreshes = kind != "project.update" || mutation.get("faviconPath").is_some();
        let outcome = self
            .engine
            .write_raw(move |connection| {
                let outcome = commit_project(connection, &command_id, &project_id, &decided)?;
                let published = published_project(&outcome, &project_id);
                Ok((outcome.map(|_| ()), published))
            })
            .await
            .map_err(|_| ProjectFailure::Failed)?;
        let current = self.engine.read(root).await.ok().flatten();
        if refreshes || current != previous {
            for root in [moved_from, current].into_iter().flatten() {
                crate::forge::enrichment::invalidate(&root);
            }
        }
        outcome
    }
}

/// Commands decided by [`mutations::decide_thread_mutation`].
const MUTATIONS: &[&str] = &[
    "thread.title.regeneration.complete",
    "thread.archive",
    "thread.unarchive",
    "thread.settle",
    "thread.unsettle",
    "thread.snooze",
    "thread.unsnooze",
    "thread.auto-settle.set",
    "thread.pin",
    "thread.unpin",
    "thread.pin.reorder",
    "thread.active.reorder",
    "thread.tag.set",
    "thread.group.set",
    "thread.tool-overrides.set",
    "thread.mark-unread",
    "thread.metadata.update",
    "thread.workspace.move",
    "thread.pull-request.link",
    "thread.pull-request.unlink",
    "thread.issue.link",
    "thread.issue.unlink",
    "thread.runtime-mode.set",
    "thread.interaction-mode.set",
    "thread.model-selection.set",
    "provider.switch",
];

/// The client command union (`OrchestrationV2Command`): every member, so an unknown type fails
/// decoding while a known one this server does not decide is refused by name.
const CLIENT_COMMANDS: &[&str] = &[
    "thread.stop",
    "thread.create",
    "thread.archive",
    "thread.guest-share.close",
    "thread.guest-message.dismiss",
    "thread.unarchive",
    "thread.delete",
    "thread.settle",
    "thread.auto-settle",
    "thread.unsettle",
    "thread.snooze",
    "thread.unsnooze",
    "thread.auto-settle.set",
    "thread.pin",
    "thread.unpin",
    "thread.tag.set",
    "thread.group.set",
    "thread.tool-overrides.set",
    "thread.pin.reorder",
    "thread.active.reorder",
    "thread.visit",
    "thread.mark-unread",
    "thread.metadata.update",
    "thread.pull-request.link",
    "thread.pull-request.unlink",
    "thread.pull-request-link.sync",
    "thread.issue.link",
    "thread.issue.unlink",
    "thread.pull-request.watch",
    "thread.pull-request.sync",
    "thread.title.regeneration.complete",
    "thread.runtime-mode.set",
    "thread.interaction-mode.set",
    "thread.model-selection.set",
    "provider-session.detach",
    "message.dispatch",
    "prepared-run.release",
    "notification.delivery.accept",
    "prepared-run.progress",
    "prepared-run.fail",
    "prepared-run.retry",
    "subagent.stop",
    "run.interrupt",
    "queued-message.promote-to-steer",
    "queue.resume",
    "queued-run.start",
    "queued-run.reorder",
    "queued-run.cancel",
    "queued-run.edit",
    "runtime-request.respond",
    "thread.user-input.dismiss",
    "checkpoint.rollback",
    "thread.fork",
    "thread.merge_back",
    "delegated_task.request",
    "delegated_task.wake-policy",
    "delegated_task.completion-delivery.acknowledge",
    "delegated_task.completion-delivery.dispose",
    "thread.created.record",
    "provider.switch",
];

/// Server-only commands this server decides; clients cannot send them.
const SERVER_COMMANDS: &[&str] = &[
    "feedback_request.record",
    "handoff_request.record",
    "thread.handoff.update",
    "thread.link-origin.adopt",
    "link_request.record",
    "delegated_task.remote.request",
    "delegated_task.remote.start",
    "delegated_task.remote.complete",
    "delegated_task.remote.stop",
    "secret_request.record",
    "thread.pull-request-watch.sync",
    "thread.pull-request-watch.checks-reopen",
    "thread.guest-share.open",
    "thread.guest-share.redeem",
    "thread.guest-message.submit",
    "thread.workspace.move",
    "thread.project.adopt-folder",
];

fn take_delegated_stop(plan: &mut Plan) -> Option<Effect> {
    let index = plan
        .effects
        .iter()
        .position(|effect| effect.request["type"] == json!("delegated-tasks.stop"))?;
    Some(plan.effects.remove(index))
}

/// The schema checks a decode would make for the keys the deciders read.
fn validate(payload: &Value) -> Result<(), CommitError> {
    let kind = str_field(payload, "type").unwrap_or_default();
    if !CLIENT_COMMANDS.contains(&kind) {
        return Err(CommitError::Invalid(format!(
            "Expected OrchestrationV2Command, got the unknown type {kind:?}"
        )));
    }
    let strings: &[&str] = match kind {
        "thread.fork" | "thread.merge_back" => &["commandId", "sourceThreadId", "targetThreadId"],
        kind if kind.starts_with("delegated_task.") || kind == "thread.created.record" => {
            &["commandId", "parentThreadId"]
        }
        "thread.visit" => &["commandId", "threadId", "visitedAt"],
        "thread.snooze" => &["commandId", "threadId", "snoozedUntil"],
        "thread.unsettle" | "thread.unsnooze" => &["commandId", "threadId", "reason"],
        "thread.auto-settle" => &["commandId", "threadId", "snapshotAt"],
        "thread.pin.reorder" | "thread.active.reorder" => &["commandId", "threadId", "orderKey"],
        "thread.tag.set" => &["commandId", "threadId", "tag"],
        "thread.pull-request.link" => &[
            "commandId",
            "threadId",
            "host",
            "repository",
            "url",
            "source",
        ],
        "thread.pull-request.unlink" => &["commandId", "threadId", "host", "repository"],
        "thread.pull-request.watch"
        | "thread.pull-request-watch.sync"
        | "thread.pull-request-link.sync" => &["commandId", "threadId", "host", "repository"],
        "thread.issue.link" => &[
            "commandId",
            "threadId",
            "tracker",
            "host",
            "scope",
            "key",
            "projectId",
            "url",
            "displayKey",
            "title",
            "source",
        ],
        "thread.issue.unlink" => &["commandId", "threadId", "tracker", "host", "scope", "key"],
        "thread.runtime-mode.set" => &["commandId", "threadId", "runtimeMode"],
        "thread.interaction-mode.set" => &["commandId", "threadId", "interactionMode"],
        "thread.user-input.dismiss" => &["commandId", "threadId", "requestId"],
        "notification.delivery.accept" => &["commandId", "threadId", "messageId"],
        "checkpoint.rollback" => &["commandId", "threadId", "scopeId", "checkpointId"],
        "queued-message.promote-to-steer" => {
            &["commandId", "threadId", "queuedRunId", "targetRunId"]
        }
        "queued-run.cancel" | "queued-run.start" | "queued-run.reorder" => {
            &["commandId", "threadId", "runId"]
        }
        "queued-run.edit" => &["commandId", "threadId", "runId", "text"],
        "thread.guest-message.dismiss" => &["commandId", "threadId", "guestMessageId"],
        "thread.create" => &["commandId", "threadId", "projectId", "title"],
        _ => &["commandId", "threadId"],
    };
    for key in strings {
        let issue = match payload.get(*key) {
            Some(Value::String(_)) => continue,
            Some(_) => "Expected string",
            None => "Missing key",
        };
        return Err(CommitError::Invalid(under(
            &format!("[\"{key}\"]"),
            issue.into(),
        )));
    }
    let present: &[&str] = match kind {
        "thread.auto-settle.set" => &["enabled"],
        "thread.tag.set" => &["tagged"],
        "thread.group.set" => &["group"],
        "thread.tool-overrides.set" => &["toolOverrides"],
        "thread.model-selection.set" | "provider.switch" => &["modelSelection"],
        "thread.pull-request.link" | "thread.pull-request.unlink" => &["number"],
        "thread.pull-request.watch" => &["number", "watching"],
        "thread.pull-request-watch.sync" => &["number", "startedAt", "watch"],
        "thread.pull-request-link.sync" => &["number", "snapshot", "stack"],
        "thread.fork" => &["sourcePoint"],
        "queued-run.reorder" => &["beforeRunId"],
        "thread.create" => &["modelSelection"],
        _ => &[],
    };
    for key in present {
        if payload.get(*key).is_none() {
            let step = format!("[\"{key}\"]");
            return Err(CommitError::Invalid(under(&step, "Missing key".into())));
        }
    }
    if let Some(update) = payload.get("limitRecovery").filter(|u| !u.is_null()) {
        let at = |step: &str, issue: &str| Err(CommitError::Invalid(under(step, issue.into())));
        for key in ["runId", "resetAt"] {
            let issue = match update.get(key) {
                Some(Value::String(_)) => continue,
                Some(_) => "Expected string",
                None => "Missing key",
            };
            return at(&format!("[\"limitRecovery\"][\"{key}\"]"), issue);
        }
        if update.get("autoResume").is_none() && update.get("snooze").is_none() {
            return at(
                "[\"limitRecovery\"]",
                "A recovery update must include autoResume or snooze.",
            );
        }
    }
    if kind == "thread.visit"
        && str_field(payload, "searchQuery").is_some_and(|q| q.encode_utf16().count() > 200)
    {
        return Err(CommitError::Invalid(
            "Expected a value with a length of at most 200\n  at [\"searchQuery\"]".into(),
        ));
    }
    Ok(())
}

/// What `projects.mutate` tells the client about refusals other than an invalid or non-empty
/// project (`ws.ts`).
const FAILED: &str = "Failed to mutate project.";

/// Why a project command was refused (`ProjectServiceError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectFailure {
    /// `ProjectInvalidError`: the detail is its message.
    Invalid(String),
    NotFound,
    /// `ProjectConflictError`: another active project owns the workspace root.
    Conflict {
        root: String,
        owner: String,
    },
    /// `ProjectNotEmptyError`, naming the project.
    NotEmpty(String),
    /// `ProjectOperationError` for `normalize-workspace`, with the root's own failure.
    Root(Value),
    /// `ProjectOperationError` for a command ID another command used, saying which.
    Reused(String),
    /// `ProjectOperationError`.
    Failed,
}

impl ProjectFailure {
    /// The `ProjectMutationError` message `projects.mutate` reports (`ws.ts`).
    pub fn message(&self) -> String {
        match self {
            Self::Invalid(detail) => detail.clone(),
            Self::NotEmpty(project_id) => format!("Project {project_id} is not empty."),
            _ => FAILED.into(),
        }
    }

    /// The service error `projects.mutate` carries as its cause, encoded as a defect.
    pub fn cause(&self, project_id: &str) -> Option<Value> {
        let (name, message) = match self {
            Self::Invalid(detail) => ("ProjectInvalidError", detail.clone()),
            Self::NotFound => (
                "ProjectNotFoundError",
                format!("Project {project_id} was not found."),
            ),
            Self::Conflict { root, owner } => (
                "ProjectConflictError",
                format!("Workspace {root} already belongs to project {owner}."),
            ),
            Self::NotEmpty(project_id) => (
                "ProjectNotEmptyError",
                format!("Project {project_id} is not empty."),
            ),
            Self::Root(cause) => {
                return Some(json!({
                    "name": "ProjectOperationError",
                    "message": format!("Project operation 'normalize-workspace' failed for {project_id}."),
                    "cause": cause,
                }));
            }
            Self::Reused(cause) => {
                return Some(json!({
                    "name": "ProjectOperationError",
                    "message": format!("Project operation 'dispatch-project-command' failed for {project_id}."),
                    "cause": cause,
                }));
            }
            Self::Failed => return None,
        };
        Some(json!({"name": name, "message": message}))
    }
}

/// `SCRIPT_RUN_COMMAND_PATTERN` for `script.<id>.run`.
fn is_script_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=24).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// `invalidScriptId`: a new script id that a run keybinding could not name.
fn invalid_script_id(scripts: Option<&Value>, existing: &[&str]) -> Option<String> {
    scripts?.as_array()?.iter().find_map(|script| {
        let id = str_field(script, "id").unwrap_or_default();
        (!existing.contains(&id) && !is_script_id(id)).then(|| {
            format!(
                "Script IDs must be 1-24 lowercase letters, digits or hyphens, starting with a letter or digit (got {} characters).",
                id.encode_utf16().count()
            )
        })
    })
}

/// `ProjectCommandRejection`: what a refused receipt stores, and the failure it reports.
enum Rejection {
    Invariant(String),
    Missing,
    Conflict { root: String, owner: String },
}

impl Rejection {
    fn encode(&self, command_type: &str, project_id: &str) -> String {
        match self {
            Self::Invariant(detail) => json!({
                "_tag": "ProjectCommandInvariantError", "commandType": command_type, "detail": detail,
            }),
            Self::Missing => json!({
                "_tag": "ProjectCommandMissingProjectError", "commandType": command_type,
                "projectId": project_id,
            }),
            Self::Conflict { root, owner } => json!({
                "_tag": "ProjectWorkspaceConflictError", "workspaceRoot": root,
                "conflictingProjectId": owner,
            }),
        }
        .to_string()
    }

    fn failure(&self) -> ProjectFailure {
        match self {
            Self::Invariant(detail) => ProjectFailure::Invalid(detail.clone()),
            Self::Missing => ProjectFailure::NotFound,
            Self::Conflict { root, owner } => ProjectFailure::Conflict {
                root: root.clone(),
                owner: owner.clone(),
            },
        }
    }
}

/// A stored refusal's failure (`decodeProjectCommandRejection`).
fn stored_rejection(error: Option<&str>) -> ProjectFailure {
    let error: Value = error
        .and_then(|e| serde_json::from_str(e).ok())
        .unwrap_or(Value::Null);
    match error["_tag"].as_str() {
        Some("ProjectWorkspaceConflictError") => ProjectFailure::Conflict {
            root: error["workspaceRoot"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            owner: error["conflictingProjectId"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        },
        Some("ProjectCommandMissingProjectError") => ProjectFailure::NotFound,
        Some("ProjectCommandInvariantError") => {
            ProjectFailure::Invalid(error["detail"].as_str().unwrap_or_default().to_owned())
        }
        _ => ProjectFailure::Failed,
    }
}

/// The committed event's sequence; none when an earlier receipt answers.
type ProjectCommit = Result<Option<i64>, ProjectFailure>;

/// What a project command comes to on the current rows (`planProjectCommand`).
enum ProjectPlan {
    /// Answered by an earlier receipt, or refused without one.
    Settled(ProjectCommit),
    Refuse(Rejection),
    Commit {
        event_type: &'static str,
        payload: Value,
        row: Option<Value>,
    },
}

fn project_command_type(mutation: &Value) -> Option<&'static str> {
    match str_field(mutation, "type")? {
        "project.create" => Some("project.create"),
        "project.update" => Some("project.meta.update"),
        "project.delete" => Some("project.delete"),
        _ => None,
    }
}

/// Records a refused project command (`commitRejectedProjectCommand`).
fn reject_project(
    connection: &Connection,
    command_id: &str,
    project_id: &str,
    command_type: &str,
    now: &str,
    rejection: Rejection,
) -> rusqlite::Result<ProjectCommit> {
    let sequence = super::shell::latest_application_sequence(connection)?;
    connection.execute(
        "INSERT OR IGNORE INTO orchestration_command_receipts (command_id, aggregate_kind,
           aggregate_id, command_type, accepted_at, result_sequence, status, error)
         VALUES (?1, 'project', ?2, ?3, ?4, ?5, 'rejected', ?6)",
        params![
            command_id,
            project_id,
            command_type,
            now,
            sequence,
            rejection.encode(command_type, project_id)
        ],
    )?;
    Ok(Err(rejection.failure()))
}

/// The other active project at `root`, if any.
fn workspace_owner(
    connection: &Connection,
    project_id: &str,
    root: &str,
) -> rusqlite::Result<Option<String>> {
    let owner: Option<String> = connection
        .query_row(
            "SELECT project_id FROM projection_projects
             WHERE workspace_root = ?1 AND deleted_at IS NULL",
            [root],
            |row| row.get(0),
        )
        .optional()?;
    Ok(owner.filter(|owner| owner != project_id))
}

fn plan_project(
    connection: &Connection,
    mutation: &Value,
    now: &str,
) -> rusqlite::Result<ProjectPlan> {
    let (Some(command_type), Some(project_id), Some(command_id)) = (
        project_command_type(mutation),
        str_field(mutation, "projectId"),
        str_field(mutation, "commandId"),
    ) else {
        return Ok(ProjectPlan::Settled(Err(ProjectFailure::Failed)));
    };
    type Receipt = (String, String, String, String, Option<String>);
    let existing: Option<Receipt> = connection
        .query_row(
            "SELECT aggregate_kind, aggregate_id, command_type, status, error
             FROM orchestration_command_receipts WHERE command_id = ?1",
            [command_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    if let Some((aggregate_kind, aggregate_id, stored_type, status, error)) = existing {
        if aggregate_kind != "project" || aggregate_id != project_id || stored_type != command_type
        {
            return Ok(ProjectPlan::Settled(Err(ProjectFailure::Reused(format!(
                "Command {command_id} was already used by {stored_type} for {aggregate_id}."
            )))));
        }
        return Ok(ProjectPlan::Settled(if status == "accepted" {
            Ok(None)
        } else {
            Err(stored_rejection(error.as_deref()))
        }));
    }
    let row = read_project_row(connection, project_id)?;
    let active = row.as_ref().filter(|row| row["deletedAt"].is_null());
    let reject = |rejection| Ok(ProjectPlan::Refuse(rejection));
    let (event_type, payload) = match command_type {
        "project.create" => {
            if row.is_some() {
                return reject(Rejection::Invariant(format!(
                    "Project '{project_id}' already exists and cannot be created twice."
                )));
            }
            if let Some(detail) = invalid_script_id(mutation.get("scripts"), &[]) {
                return reject(Rejection::Invariant(detail));
            }
            let root = str_field(mutation, "workspaceRoot")
                .unwrap_or_default()
                .trim()
                .to_owned();
            if let Some(owner) = workspace_owner(connection, project_id, &root)? {
                return reject(Rejection::Conflict { root, owner });
            }
            let mut payload = json!({
                "projectId": project_id,
                "title": str_field(mutation, "title").unwrap_or_default().trim(),
                "workspaceRoot": root,
                "defaultModelSelection": mutation.get("defaultModelSelection").cloned().unwrap_or(Value::Null),
                "faviconPath": null,
                "projectIcon": null,
                "scripts": mutation.get("scripts").cloned().unwrap_or_else(|| json!([])),
            });
            if let Some(folders) = mutation["trackedFolders"]
                .as_array()
                .filter(|f| !f.is_empty())
            {
                payload["trackedFolders"] = json!(folders);
            }
            payload["createdAt"] = json!(now);
            payload["updatedAt"] = json!(now);
            ("project.created", payload)
        }
        "project.meta.update" => {
            let Some(active) = active else {
                return reject(Rejection::Missing);
            };
            if mutation["projectIcon"]["kind"] == "monogram"
                && unicode_segmentation::UnicodeSegmentation::graphemes(
                    mutation["projectIcon"]["text"].as_str().unwrap_or_default(),
                    true,
                )
                .count()
                    > 2
            {
                return reject(Rejection::Invariant(
                    "Project monograms must contain at most two characters.".into(),
                ));
            }
            let existing_ids: Vec<&str> = active["scripts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|script| str_field(script, "id"))
                .collect();
            if let Some(detail) = invalid_script_id(mutation.get("scripts"), &existing_ids) {
                return reject(Rejection::Invariant(detail));
            }
            if let Some(root) =
                str_field(mutation, "workspaceRoot").filter(|root| *root != active["workspaceRoot"])
                && let Some(owner) = workspace_owner(connection, project_id, root)?
            {
                return reject(Rejection::Conflict {
                    root: root.to_owned(),
                    owner,
                });
            }
            let mut payload = Map::new();
            payload.insert("projectId".into(), json!(project_id));
            for key in [
                "title",
                "workspaceRoot",
                "defaultModelSelection",
                "defaultThreadEnvMode",
                "autoPull",
                "faviconPath",
                "projectIcon",
                "scripts",
                "trackedFolders",
            ] {
                if let Some(value) = mutation.get(key) {
                    if key == "workspaceRoot" && value == &active["workspaceRoot"] {
                        continue;
                    }
                    payload.insert(key.into(), value.clone());
                }
            }
            if let Some(pinned) = mutation["pinned"].as_bool() {
                let at = if pinned {
                    active["pinnedAt"].as_str().unwrap_or(now).to_owned()
                } else {
                    String::new()
                };
                payload.insert(
                    "pinnedAt".into(),
                    if pinned { json!(at) } else { Value::Null },
                );
            }
            if let Some(archived) = mutation["archived"].as_bool() {
                let at = active["archivedAt"].as_str().unwrap_or(now).to_owned();
                payload.insert(
                    "archivedAt".into(),
                    if archived { json!(at) } else { Value::Null },
                );
            }
            payload.insert("updatedAt".into(), json!(now));
            ("project.meta-updated", Value::Object(payload))
        }
        _ => {
            if active.is_none() {
                return reject(Rejection::Missing);
            }
            let threads: i64 = connection.query_row(
                "SELECT COUNT(*) FROM orchestration_v2_projection_threads
                 WHERE project_id = ?1 AND deleted_at IS NULL",
                [project_id],
                |row| row.get(0),
            )?;
            if threads > 0 {
                // `ProjectNotEmptyError`: `delete_project_threads` runs before this command.
                return Ok(ProjectPlan::Settled(Err(ProjectFailure::NotEmpty(
                    project_id.to_owned(),
                ))));
            }
            (
                "project.deleted",
                json!({"projectId": project_id, "deletedAt": now}),
            )
        }
    };
    Ok(ProjectPlan::Commit {
        event_type,
        payload,
        row,
    })
}

fn published_project(outcome: &ProjectCommit, project_id: &str) -> Option<Published> {
    match outcome {
        Ok(Some(sequence)) => Some(Published::Project {
            sequence: *sequence,
            project_id: project_id.to_owned(),
        }),
        _ => None,
    }
}

/// Commits a project command the server decided inside its own write.
pub(crate) fn publish_project_command(
    connection: &Connection,
    command: &Value,
) -> rusqlite::Result<Option<Published>> {
    let text = |key| str_field(command, key).unwrap_or_default();
    let project_id = text("projectId");
    let outcome = commit_project(connection, text("commandId"), project_id, command)?;
    Ok(published_project(&outcome, project_id))
}

/// Commits one project command. A refusal is recorded as a rejected receipt, so a retry reports
/// it again.
fn commit_project(
    connection: &Connection,
    command_id: &str,
    project_id: &str,
    mutation: &Value,
) -> rusqlite::Result<ProjectCommit> {
    let now = now_iso();
    let command_type = project_command_type(mutation).unwrap_or_default();
    let (event_type, payload, row) = match plan_project(connection, mutation, &now)? {
        ProjectPlan::Settled(outcome) => return Ok(outcome),
        ProjectPlan::Refuse(rejection) => {
            return reject_project(
                connection,
                command_id,
                project_id,
                command_type,
                &now,
                rejection,
            );
        }
        ProjectPlan::Commit {
            event_type,
            payload,
            row,
        } => (event_type, payload, row),
    };
    connection.execute(
        "INSERT INTO orchestration_command_receipts (command_id, aggregate_kind, aggregate_id,
           command_type, accepted_at, result_sequence, status, error)
         VALUES (?1, 'project', ?2, ?3, ?4, 0, 'accepted', NULL)",
        params![command_id, project_id, command_type, now],
    )?;
    let sequence: i64 = connection.query_row(
        "INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id, stream_version,
           event_type, occurred_at, command_id, causation_event_id, correlation_id, actor_kind,
           payload_json, metadata_json, application_event_version)
         VALUES (?1, 'project', ?2,
           COALESCE((SELECT stream_version + 1 FROM orchestration_events
                     WHERE aggregate_kind = 'project' AND stream_id = ?2
                     ORDER BY stream_version DESC LIMIT 1), 0),
           ?3, ?4, ?5, NULL, ?5, 'client', ?6, '{}', 2)
         RETURNING sequence",
        params![
            ids::event(),
            project_id,
            event_type,
            now,
            command_id,
            payload.to_string()
        ],
        |row| row.get(0),
    )?;
    apply_project(connection, event_type, &payload, row)?;
    connection.execute(
        "UPDATE orchestration_command_receipts SET result_sequence = ?2 WHERE command_id = ?1",
        params![command_id, sequence],
    )?;
    Ok(Ok(Some(sequence)))
}

/// `ProjectStore.apply`.
fn apply_project(
    connection: &Connection,
    event_type: &str,
    payload: &Value,
    existing: Option<Value>,
) -> rusqlite::Result<()> {
    let row = match (event_type, existing) {
        ("project.created", _) => json!({
            "projectId": payload["projectId"],
            "title": payload["title"],
            "hasCustomTitle": false,
            "workspaceRoot": payload["workspaceRoot"],
            "defaultModelSelection": payload["defaultModelSelection"],
            "defaultThreadEnvMode": payload.get("defaultThreadEnvMode").cloned().unwrap_or(Value::Null),
            "autoPull": false,
            "faviconPath": payload.get("faviconPath").cloned().unwrap_or(Value::Null),
            "projectIcon": payload.get("projectIcon").cloned().unwrap_or(Value::Null),
            "scripts": payload["scripts"],
            "trackedFolders": payload.get("trackedFolders").cloned().unwrap_or_else(|| json!([])),
            "pinnedAt": null,
            "archivedAt": null,
            "createdAt": payload["createdAt"],
            "updatedAt": payload["updatedAt"],
            "deletedAt": null,
        }),
        (_, None) => return Ok(()),
        ("project.deleted", Some(mut row)) => {
            row["deletedAt"] = payload["deletedAt"].clone();
            row["updatedAt"] = payload["deletedAt"].clone();
            row
        }
        (_, Some(mut row)) => {
            if let Value::Object(fields) = payload {
                for (key, value) in fields {
                    if key == "projectId" {
                        continue;
                    }
                    row[key.as_str()] = value.clone();
                    if key == "title" {
                        row["hasCustomTitle"] = json!(true);
                    }
                }
            }
            row
        }
    };
    let json_text = |key: &str| -> Option<String> {
        match &row[key] {
            Value::Null => None,
            value => Some(value.to_string()),
        }
    };
    let text = |key: &str| row[key].as_str().map(str::to_owned);
    connection.execute(
        "INSERT INTO projection_projects (project_id, title, has_custom_title, workspace_root,
           default_model_selection_json, default_thread_env_mode, auto_pull, favicon_path,
           project_icon_json, scripts_json, tracked_folders_json, pinned_at, archived_at,
           created_at, updated_at, deleted_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
         ON CONFLICT (project_id) DO UPDATE SET
           title = CASE WHEN projection_projects.has_custom_title = 1 AND excluded.has_custom_title = 0
             THEN projection_projects.title ELSE excluded.title END,
           has_custom_title = MAX(projection_projects.has_custom_title, excluded.has_custom_title),
           workspace_root = excluded.workspace_root,
           default_model_selection_json = excluded.default_model_selection_json,
           default_thread_env_mode = excluded.default_thread_env_mode,
           auto_pull = excluded.auto_pull, favicon_path = excluded.favicon_path,
           project_icon_json = excluded.project_icon_json, scripts_json = excluded.scripts_json,
           tracked_folders_json = excluded.tracked_folders_json, pinned_at = excluded.pinned_at,
           archived_at = excluded.archived_at, created_at = excluded.created_at,
           updated_at = excluded.updated_at, deleted_at = excluded.deleted_at",
        params![
            text("projectId"),
            text("title"),
            i64::from(row["hasCustomTitle"] == json!(true)),
            text("workspaceRoot"),
            json_text("defaultModelSelection"),
            text("defaultThreadEnvMode"),
            i64::from(row["autoPull"] == json!(true)),
            text("faviconPath"),
            json_text("projectIcon"),
            row["scripts"].to_string(),
            row["trackedFolders"].to_string(),
            text("pinnedAt"),
            text("archivedAt"),
            text("createdAt"),
            text("updatedAt"),
            text("deletedAt"),
        ],
    )?;
    Ok(())
}

pub(crate) fn read_project_row(
    connection: &Connection,
    project_id: &str,
) -> rusqlite::Result<Option<Value>> {
    connection
        .query_row(
            "SELECT title, has_custom_title, workspace_root, default_model_selection_json,
               default_thread_env_mode, auto_pull, favicon_path, project_icon_json, scripts_json,
               tracked_folders_json, pinned_at, archived_at, created_at, updated_at, deleted_at
             FROM projection_projects WHERE project_id = ?1",
            [project_id],
            |row| {
                let parsed = |index: usize| -> rusqlite::Result<Value> {
                    Ok(match row.get::<_, Option<String>>(index)? {
                        Some(text) => parse_payload(&text)?,
                        None => Value::Null,
                    })
                };
                Ok(json!({
                    "projectId": project_id,
                    "title": row.get::<_, String>(0)?,
                    "hasCustomTitle": row.get::<_, i64>(1)? != 0,
                    "workspaceRoot": row.get::<_, String>(2)?,
                    "defaultModelSelection": parsed(3)?,
                    "defaultThreadEnvMode": row.get::<_, Option<String>>(4)?,
                    "autoPull": row.get::<_, i64>(5)? != 0,
                    "faviconPath": row.get::<_, Option<String>>(6)?,
                    "projectIcon": parsed(7)?,
                    "scripts": parsed(8)?,
                    "trackedFolders": parsed(9)?,
                    "pinnedAt": row.get::<_, Option<String>>(10)?,
                    "archivedAt": row.get::<_, Option<String>>(11)?,
                    "createdAt": row.get::<_, String>(12)?,
                    "updatedAt": row.get::<_, String>(13)?,
                    "deletedAt": row.get::<_, Option<String>>(14)?,
                }))
            },
        )
        .optional()
}

/// `metadataUpdateContinuation`: the message a workspace handoff queues behind the active turn,
/// as the agent's own, from T3's tools.
fn metadata_update_continuation(payload: &Value) -> Option<t3_protocol::commands::MessageDispatch> {
    let continuation = payload.get("continuation")?;
    serde_json::from_value(json!({
        "type": "message.dispatch",
        "commandId": payload["commandId"],
        "threadId": payload["threadId"],
        "messageId": continuation["messageId"],
        "text": continuation["text"],
        "attachments": [],
        "dispatchMode": {"type": "queue_after_active"},
        "createdBy": "agent",
        "creationSource": "mcp",
    }))
    .ok()
}
