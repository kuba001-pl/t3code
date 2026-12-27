//! Shells a Grok Build agent leaves running (`backgroundShells` in provider-cursor's adapter.ts):
//! they are listed on the provider thread, a Stop ends them, and one that ends by itself wakes
//! the thread's agent.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::cursor::{Command, CursorSession, LiveAgent, Sessions};
use super::cursor_adapter::DRIVER;
use super::notification::{Report, background_work_notification};
use super::{Providers, continuations, lock};
use crate::orchestration::sink::Event;
use crate::time::now_iso;

/// `BACKGROUND_SHELL_DETAIL_COMMAND_MAX_LENGTH`.
const DETAIL_COMMAND_MAX: usize = 200;

struct Shell {
    /// The id Cursor gave the agent.
    id: String,
    run_id: String,
    pid: Option<i64>,
    command: String,
    awaited: bool,
    needs_user_action: bool,
}

#[derive(Default)]
pub(super) struct Shells {
    running: Vec<Shell>,
    /// The run that last sent the agent something: what starts now is its.
    run_id: String,
    /// Runs a Stop ended; a shell of theirs that is reported only afterwards is stopped too.
    stopped_runs: HashSet<String>,
    /// A Stop or a closed session drops the wakes still queued behind another run
    /// (`wakeGeneration`).
    wakes: continuations::Held,
    /// The provider thread the last turn left, while none runs.
    idle_thread: Option<Value>,
    /// How often the list changed.
    changes: u64,
    /// The worker died under a turn. The list stays as that turn ended with it, so the session's
    /// release tells the agent what it lost.
    cut: bool,
}

impl Shells {
    /// `withBackgroundShells`.
    fn pending(&self) -> Value {
        self.pending_without(None)
    }

    fn pending_without(&self, run_id: Option<&str>) -> Value {
        self.running
            .iter()
            .filter(|shell| run_id != Some(shell.run_id.as_str()))
            .map(|shell| {
                let mut task =
                    json!({"taskId": shell.id, "kind": "command", "command": shell.command});
                let description = shell.command.trim();
                if !description.is_empty() {
                    task["description"] = json!(description);
                }
                if shell.awaited {
                    task["awaited"] = json!(true);
                }
                if shell.needs_user_action {
                    task["needsUserAction"] = json!(true);
                }
                task
            })
            .collect()
    }

    fn start(&mut self, shell: Shell) {
        self.changes += 1;
        match self.running.iter_mut().find(|known| known.id == shell.id) {
            Some(known) => *known = shell,
            None => self.running.push(shell),
        }
    }

    fn end(&mut self, id: &str) -> Option<Shell> {
        let at = self.running.iter().position(|shell| shell.id == id)?;
        self.changes += 1;
        Some(self.running.remove(at))
    }

    fn drop_wakes(&mut self) -> Vec<String> {
        self.wakes = continuations::Held::default();
        self.running.iter().map(|shell| shell.id.clone()).collect()
    }
}

/// `cursorBackgroundShellDetail`: what the woken agent reads.
fn detail(command: &str, exit_code: Option<i64>, output_path: Option<&str>) -> String {
    let mut shown: String = command.chars().take(DETAIL_COMMAND_MAX).collect();
    if shown.len() < command.len() {
        shown.push_str("...");
    }
    let exit = exit_code.map_or_else(String::new, |code| format!(" (exit {code})"));
    let header = format!("Background command completed{exit}: {shown}");
    match output_path {
        Some(path) => format!("{header}\n\nOutput: {path}"),
        None => header,
    }
}

impl CursorSession {
    pub(super) fn pending_shells(&self) -> Value {
        lock(&self.shells).pending()
    }

    /// The list as a turn starts, and as it is by then when the run already started a shell.
    pub(super) fn opening_shells(&self, run_id: &str) -> (Value, Option<Value>) {
        let shells = lock(&self.shells);
        let has_own = shells.running.iter().any(|shell| shell.run_id == run_id);
        (
            shells.pending_without(Some(run_id)),
            has_own.then(|| shells.pending()),
        )
    }

    pub(super) fn cut_shells(&self) {
        lock(&self.shells).cut = true;
    }

    pub(super) fn runs_shells(&self) -> bool {
        !lock(&self.shells).running.is_empty()
    }

    /// A run is about to be sent to the agent, whose shells are its own.
    pub(super) fn shells_belong_to(&self, run_id: &str) {
        let mut shells = lock(&self.shells);
        shells.run_id = run_id.to_owned();
        shells.idle_thread = None;
    }

    /// The list a turn's last events carry, and its version for [`Self::shells_outlive_turn`].
    pub(super) fn settled_shells(&self) -> (Value, u64) {
        let shells = lock(&self.shells);
        (shells.pending(), shells.changes)
    }

    /// The turn is recorded ended: what changes from now on is stored without a run.
    pub(super) async fn shells_outlive_turn(
        &self,
        providers: &Providers,
        thread: Value,
        seen: u64,
    ) {
        let changed = {
            let mut shells = lock(&self.shells);
            shells.idle_thread = Some(thread);
            shells.changes != seen
        };
        if changed {
            self.publish_shells(providers, false).await;
        }
    }

    /// `publishBackgroundShells`.
    async fn publish_shells(&self, providers: &Providers, stopped: bool) {
        let active = lock(&self.active).clone();
        if let Some(active) = active
            && active.commands.send(Command::Shells).is_ok()
        {
            return;
        }
        let thread = {
            let mut shells = lock(&self.shells);
            let pending = shells.pending();
            let stopped = stopped || shells.stopped_runs.contains(&shells.run_id);
            let Some(thread) = shells.idle_thread.as_mut() else {
                return;
            };
            thread["pendingBackgroundTasks"] = pending;
            // No wake follows a shell that was stopped, so nothing would end this state again.
            if stopped {
                thread["status"] = json!("idle");
            }
            thread["updatedAt"] = json!(now_iso());
            thread.clone()
        };
        let event = Event::new(
            &self.thread_id,
            "provider-thread.updated",
            &now_iso(),
            thread,
        )
        .driver(Some(DRIVER))
        .instance(Some(&self.instance_id));
        if let Err(error) = providers.engine().write_owned(vec![event]).await {
            eprintln!("cursor: failed to record the background shells: {error}");
        }
    }

    /// `onBackgroundShell`.
    async fn on_shell(&self, providers: &Providers, live: &Arc<LiveAgent>, event: &Value) {
        let id = event["id"].as_str().unwrap_or_default().to_owned();
        let command = event["command"].as_str().unwrap_or_default();
        if event["type"] == "started" {
            {
                let mut shells = lock(&self.shells);
                let run_id = shells.run_id.clone();
                if shells.stopped_runs.contains(&run_id) {
                    drop(shells);
                    stop_shells(live, vec![id]);
                    return;
                }
                shells.start(Shell {
                    id,
                    run_id,
                    pid: event["pid"].as_i64(),
                    command: command.to_owned(),
                    awaited: false,
                    needs_user_action: false,
                });
            }
            self.publish_shells(providers, false).await;
            return;
        }
        let Some(shell) = lock(&self.shells).end(&id) else {
            return;
        };
        self.publish_shells(providers, event["stopped"] == true)
            .await;
        // Nobody waits to hear about a shell the agent or a Stop killed.
        if event["stopped"] == true {
            return;
        }
        // The run that started it is still working, so the agent can read the result itself.
        let is_read = lock(&self.active).as_ref().is_some_and(|active| {
            active.run_id == shell.run_id && !active.ended.load(Ordering::SeqCst)
        });
        if is_read {
            return;
        }
        let exit_code = event["exitCode"].as_i64();
        let mut notification = background_work_notification(&[Report {
            kind: "command",
            label: Some(command.to_owned()),
            outcome: match exit_code {
                Some(0) => "completed",
                None => "unknown",
                Some(_) => "failed",
            },
            child_thread_id: None,
            exit_code,
        }])
        .unwrap_or_default();
        notification["detail"] = json!(command);
        let wake = continuations::dispatch_command(
            &self.thread_id,
            &detail(command, exit_code, event["outputPath"].as_str()),
            notification,
            "server",
        );
        let offer = lock(&self.shells).wakes.offer(wake);
        providers.continuations.offer(offer);
    }

    /// `stopBackgroundShells`: what discarded runs left running must not wake the thread.
    pub(super) fn discard_shells(&self, live: &Arc<LiveAgent>) {
        let ids = {
            let mut shells = lock(&self.shells);
            let ids = shells.drop_wakes();
            shells.running.clear();
            shells.changes += 1;
            ids
        };
        stop_shells(live, ids);
    }

    /// `stopBackgroundShells` as the session closes, which waits until the worker did.
    pub(super) async fn end_shells(&self, live: &Arc<LiveAgent>) {
        let ids = lock(&self.shells).drop_wakes();
        let stops = futures_util::future::join_all(ids.iter().map(|id| live.stop_shell(id)));
        let _ = tokio::time::timeout(super::cursor::WORKER_CLOSE_TIMEOUT, stops).await;
    }
}

fn stop_shells(live: &Arc<LiveAgent>, ids: Vec<String>) {
    for id in ids {
        let live = live.clone();
        tokio::spawn(async move { live.stop_shell(&id).await });
    }
}

/// Follows what the worker reports about one agent's shells until the agent closes.
pub(super) fn follow(
    providers: Weak<Providers>,
    session: Weak<CursorSession>,
    live: Arc<LiveAgent>,
    mut events: mpsc::UnboundedReceiver<Value>,
) {
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            let (Some(providers), Some(session)) = (providers.upgrade(), session.upgrade()) else {
                return;
            };
            session.on_shell(&providers, &live, &event).await;
        }
        // Shells live in the worker's process tree, so a dead worker ended them too.
        let (Some(providers), Some(session)) = (providers.upgrade(), session.upgrade()) else {
            return;
        };
        if lock(&session.active).is_some() || lock(&session.shells).cut {
            return;
        }
        while !session.gone.load(Ordering::SeqCst) {
            {
                let mut shells = lock(&session.shells);
                let Some(id) = shells.running.first().map(|shell| shell.id.clone()) else {
                    return;
                };
                shells.end(&id);
            }
            session.publish_shells(&providers, false).await;
        }
    });
}

impl Sessions {
    /// A user's Stop ends what the agent left running too (`requestRuntimeRestart`).
    pub async fn stop_shells(&self, provider_session_id: &str) {
        let Some(session) = self.get(provider_session_id).await else {
            return;
        };
        let ids = {
            let mut shells = lock(&session.shells);
            let run_id = shells.run_id.clone();
            shells.stopped_runs.insert(run_id);
            shells.drop_wakes()
        };
        if let Some(live) = session.live() {
            stop_shells(&live, ids);
        }
    }

    /// `awaitBackgroundTasks`: the ids it matched; `None` when the session is not a Grok Build
    /// one. Cursor shows the agent a shell's id and its pid; either names it.
    pub async fn await_background_tasks(
        &self,
        providers: &Providers,
        provider_session_id: &str,
        task_ids: &[String],
        awaited: bool,
        needs_user_action: bool,
    ) -> Option<Vec<String>> {
        let session = self.get(provider_session_id).await?;
        let mut matched: Vec<String> = Vec::new();
        {
            let mut shells = lock(&session.shells);
            for id in task_ids {
                if matched.contains(id) {
                    continue;
                }
                let at = shells
                    .running
                    .iter()
                    .position(|shell| shell.id == *id)
                    .or_else(|| {
                        shells
                            .running
                            .iter()
                            .position(|shell| shell.pid.is_some_and(|pid| pid.to_string() == *id))
                    });
                if let Some(at) = at {
                    shells.running[at].awaited = awaited;
                    shells.running[at].needs_user_action = needs_user_action;
                    shells.changes += 1;
                    matched.push(id.clone());
                }
            }
        }
        if !matched.is_empty() {
            session.publish_shells(providers, false).await;
        }
        Some(matched)
    }
}
