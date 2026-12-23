//! Codex's `/goal`: Codex keeps the goal and starts turns for it on its own. T3 adopts those turns
//! into the run that works on the goal and pauses the goal once no run owns it
//! (`goalsByNativeThread` and what surrounds it in `CodexAdapterV2.ts`).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};

use super::codex::CodexSession;
use super::lock;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

/// Codex starts the next goal turn milliseconds after the last one completes.
pub(super) const CONTINUATION_GRACE: Duration = Duration::from_secs(5);
const MAX_OBJECTIVE_CHARS: usize = 4_000;

/// The thread load of a run a server restart cut off. Codex goes on with an active goal on load, in
/// a turn no run owns; T3 stops that turn and keeps the goal active for the run's own turn.
struct RestartLoad {
    run_id: String,
    /// Codex accepted the load; until then another writer can own the thread.
    loaded: bool,
    /// The run ended without taking the goal over, and the goal is not paused yet.
    ended: bool,
}

/// A turn Codex runs that no run owns. The next prompt waits for its end.
struct Orphan {
    native_turn_id: String,
    /// Codex has not started it yet, so it is stopped once it does.
    queued: bool,
}

#[derive(Default)]
struct ThreadGoal {
    /// What Codex last reported (`null` is no goal); `None` before it has.
    known: Option<Value>,
    /// Paused by T3 until a delegated task wakes the thread.
    paused_for_wake: bool,
    /// The goal is about to be made active, unless a Stop comes first.
    activation: Option<Activation>,
    restart: Option<RestartLoad>,
    /// Setting a goal passes through cleared and paused states; only the result shows.
    quiet: bool,
    orphan: Option<Orphan>,
    /// The provider thread as last recorded, once this session ran a turn on it.
    record: Option<(String, Value)>,
    /// The record its run started with.
    run_record: Option<(String, Value)>,
}

struct Activation {
    stopped: bool,
    /// The objective of a goal that waited for this wake, to wait again if the start fails.
    wake_objective: Option<String>,
}

#[derive(Default)]
pub(super) struct Goals(Mutex<HashMap<String, ThreadGoal>>);

/// `providerGoalFromCodex`.
fn from_codex(goal: &Value) -> Value {
    let objective = goal["objective"].as_str().unwrap_or_default().trim();
    if objective.is_empty() {
        return Value::Null;
    }
    let status = match goal["status"].as_str() {
        Some("usageLimited") => "usage_limited",
        Some("budgetLimited") => "budget_limited",
        Some(status) => status,
        None => "active",
    };
    let count = |value: &Value| value.as_i64().unwrap_or(0).max(0);
    json!({"objective": objective, "status": status, "tokensUsed": count(&goal["tokensUsed"]),
        "tokenBudget": goal["tokenBudget"], "timeUsedSeconds": count(&goal["timeUsedSeconds"])})
}

/// `describeCodexGoal`.
pub(super) fn describe(goal: &Value) -> String {
    let text = |key: &str| goal[key].as_str().unwrap_or_default();
    format!(
        "Goal {}: {}",
        text("status").replacen('_', " ", 1),
        text("objective")
    )
}

/// `validateCodexGoalObjective`.
pub(super) fn too_long(objective: &str) -> Option<String> {
    let length = objective.chars().count();
    (length > MAX_OBJECTIVE_CHARS).then(|| {
        format!("The goal objective is {length} characters; Codex supports at most {MAX_OBJECTIVE_CHARS}. Shorten it and send /goal again. The current goal was not changed.")
    })
}

/// `withRestartGoalContext`: Codex records the stopped turns as interrupted, so an empty turn would
/// read as a request to stop the goal.
pub(super) fn restart_text(text: &str, objective: &str) -> String {
    let context = format!(
        "This thread's goal was not paused or changed, and it is still active. Do not call create_goal. For context, the goal is: {objective}"
    );
    if text.is_empty() {
        context
    } else {
        format!("{text}\n\n{context}")
    }
}

impl ThreadGoal {
    fn status(&self) -> Option<&str> {
        self.known.as_ref()?["status"].as_str()
    }

    /// `recordNativeGoal`.
    fn record_goal(&mut self, goal: Value, previous: &Value) {
        if let Some(activation) = &mut self.activation
            && (goal.is_null()
                || goal["objective"].as_str() != activation.wake_objective.as_deref()
                || goal["status"] == "active"
                || goal["status"] == "complete")
        {
            activation.wake_objective = None;
        }
        if goal["status"] != "paused" {
            self.paused_for_wake = false;
        } else if self.known.is_none()
            && previous["status"] == "paused"
            && previous["resumeOnWake"] == true
            && previous["objective"] == goal["objective"]
        {
            self.paused_for_wake = true;
        }
        self.known = Some(goal);
    }

    fn recorded(&self) -> Value {
        self.record
            .as_ref()
            .map_or(Value::Null, |(_, record)| record["goal"].clone())
    }

    /// `emitGoalUpdate`: the provider thread with its goal, when that changed.
    fn update(&mut self, instance_id: &str) -> Option<Event> {
        let mut goal = self.known.clone().filter(|_| !self.quiet)?;
        if goal["status"] == "paused" && self.paused_for_wake {
            goal["resumeOnWake"] = json!(true);
        }
        let (thread_id, record) = self.record.as_mut()?;
        if record["goal"] == goal {
            return None;
        }
        let now = now_iso();
        record["goal"] = goal;
        record["updatedAt"] = json!(now);
        Some(
            Event::new(thread_id, "provider-thread.updated", &now, record.clone())
                .driver(Some("codex"))
                .instance(Some(instance_id)),
        )
    }
}

impl Goals {
    fn with<T>(&self, native: &str, read: impl FnOnce(&mut ThreadGoal) -> T) -> T {
        read(lock(&self.0).entry(native.to_owned()).or_default())
    }

    fn peek<T: Default>(&self, native: &str, read: impl FnOnce(&ThreadGoal) -> T) -> T {
        lock(&self.0).get(native).map(read).unwrap_or_default()
    }

    /// `rememberRootProviderThread`.
    pub(super) fn remember(&self, native: &str, thread_id: &str, record: &Value) {
        let mut record = record.clone();
        for (key, empty) in [
            ("nativeMetadata", Value::Null),
            ("pendingBackgroundTasks", json!([])),
        ] {
            if record.get(key).is_none() {
                record[key] = empty;
            }
        }
        self.with(native, |goal| {
            goal.record = Some((thread_id.to_owned(), record));
        });
    }

    /// `remember`, for the thread a run starts with; each of its turns shows the goal again.
    pub(super) fn begin_run(&self, native: &str, thread_id: &str, record: &Value) {
        self.remember(native, thread_id, record);
        self.with(native, |goal| goal.run_record = goal.record.clone());
    }

    pub(super) fn begin_turn(&self, native: &str) {
        self.with(native, |goal| {
            if goal.run_record.is_some() {
                goal.record = goal.run_record.clone();
            }
        });
    }

    pub(super) fn known(&self, native: &str) -> Option<Value> {
        self.peek(native, |goal| goal.known.clone())
    }

    pub(super) fn is_active(&self, native: &str) -> bool {
        self.peek(native, |goal| goal.status() == Some("active"))
    }

    pub(super) fn paused_for_wake(&self, native: &str) -> bool {
        self.peek(native, |goal| {
            goal.paused_for_wake && goal.status() == Some("paused")
        })
    }

    pub(super) fn forget_wake(&self, native: &str) {
        self.with(native, |goal| goal.paused_for_wake = false);
    }

    /// Whether a completed turn waits for the goal's next one.
    pub(super) fn holds(&self, native: &str) -> bool {
        self.peek(native, |goal| {
            goal.status() == Some("active")
                || goal
                    .activation
                    .as_ref()
                    .is_some_and(|activation| !activation.stopped)
        })
    }

    pub(super) fn orphan(&self, native: &str) -> Option<String> {
        self.peek(native, |goal| {
            goal.orphan
                .as_ref()
                .map(|orphan| orphan.native_turn_id.clone())
        })
    }

    pub(super) fn set_orphan(&self, native: &str, native_turn_id: &str, queued: bool) {
        self.with(native, |goal| {
            goal.orphan = Some(Orphan {
                native_turn_id: native_turn_id.to_owned(),
                queued,
            });
        });
    }

    /// Whether the turn that starts is a queued one T3 gave up on.
    fn starts_queued_orphan(&self, native: &str, native_turn_id: &str) -> bool {
        self.with(native, |goal| {
            goal.orphan.as_mut().is_some_and(|orphan| {
                orphan.native_turn_id == native_turn_id && std::mem::take(&mut orphan.queued)
            })
        })
    }

    pub(super) fn end_orphan(&self, native: &str, native_turn_id: Option<&str>) {
        if let Some(goal) = lock(&self.0).get_mut(native)
            && goal.orphan.as_ref().is_some_and(|orphan| {
                native_turn_id.is_none_or(|turn| turn == orphan.native_turn_id)
            })
        {
            goal.orphan = None;
        }
    }

    pub(super) fn set_quiet(&self, native: &str, quiet: bool) {
        self.with(native, |goal| goal.quiet = quiet);
    }

    /// A thread load begins: `restart` names the run a server restart cut off.
    pub(super) fn begin_load(&self, native: &str, restart: Option<&str>) {
        self.with(native, |goal| {
            goal.quiet = true;
            match &mut goal.restart {
                Some(load) if load.ended => load.loaded = false,
                load => {
                    *load = restart.map(|run_id| RestartLoad {
                        run_id: run_id.to_owned(),
                        loaded: false,
                        ended: false,
                    });
                }
            }
        });
    }

    pub(super) fn end_load(&self, native: &str, loaded: bool) {
        self.with(native, |goal| {
            goal.quiet = false;
            if loaded && let Some(load) = &mut goal.restart {
                load.loaded = true;
            }
        });
    }

    pub(super) fn drop_load(&self, native: &str) {
        if let Some(goal) = lock(&self.0).get_mut(native) {
            goal.restart = None;
        }
    }

    pub(super) fn begin_activation(&self, native: &str) {
        self.with(native, |goal| {
            let waited = std::mem::take(&mut goal.paused_for_wake);
            let objective = goal
                .known
                .as_ref()
                .and_then(|known| known["objective"].as_str());
            goal.activation = Some(Activation {
                stopped: false,
                wake_objective: objective.filter(|_| waited).map(str::to_owned),
            });
        });
    }

    fn activation_stopped(&self, native: &str) -> bool {
        self.peek(native, |goal| {
            goal.activation
                .as_ref()
                .is_some_and(|activation| activation.stopped)
        })
    }

    /// The activation is over; a goal that waited for a wake whose turn failed waits again.
    pub(super) fn end_activation(&self, native: &str, failed: bool) {
        self.with(native, |goal| {
            let Some(activation) = goal.activation.take() else {
                return;
            };
            let objective = goal
                .known
                .as_ref()
                .and_then(|known| known["objective"].as_str());
            if failed
                && !activation.stopped
                && goal.status() == Some("paused")
                && objective == activation.wake_objective.as_deref()
            {
                goal.paused_for_wake = true;
            }
        });
    }
}

impl CodexSession {
    pub(super) fn goal_update(&self, native: &str) -> Vec<Event> {
        self.goals
            .with(native, |goal| goal.update(&self.instance_id()))
            .into_iter()
            .collect()
    }

    /// What Codex says about a thread's goal, or a turn no run owns.
    pub(super) fn on_goal_message(&self, method: &str, params: &Value) -> Vec<Event> {
        let Some(native) = params["threadId"].as_str() else {
            return Vec::new();
        };
        match method {
            "thread/goal/updated" | "thread/goal/cleared" => {
                self.note_goal(native, &params["goal"]);
                self.goal_update(native)
            }
            "turn/completed" => {
                self.goals.end_orphan(native, params["turn"]["id"].as_str());
                Vec::new()
            }
            "thread/closed" => {
                self.goals.end_orphan(native, None);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    pub(super) fn note_goal(&self, native: &str, goal: &Value) {
        self.goals.with(native, |state| {
            let previous = state.recorded();
            state.record_goal(from_codex(goal), &previous);
        });
    }

    /// Reads a goal Codex has not reported; `previous` is the one T3 last recorded.
    pub(super) async fn read_goal(
        &self,
        native: &str,
        previous: &Value,
    ) -> Result<(), super::acp::AcpError> {
        let read = self
            .goal_request("thread/goal/get", json!({"threadId": native}))
            .await;
        let goal = match read {
            // A Codex without goals has none to read (`isCodexGoalsUnsupportedError`).
            Err(super::acp::AcpError::Rpc { code: -32601, .. }) => Value::Null,
            Err(super::acp::AcpError::Rpc {
                code: -32600,
                message,
                ..
            }) if message == "goals feature is disabled"
                || message.starts_with("Invalid request: unknown variant") =>
            {
                Value::Null
            }
            Err(error) if self.goals.known(native).is_none() => return Err(error),
            Err(_) => return Ok(()),
            Ok(goal) => goal,
        };
        self.goals.with(native, |state| {
            if state.known.is_none() {
                state.record_goal(goal, previous);
            }
        });
        Ok(())
    }

    async fn goal_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, super::acp::AcpError> {
        let client = self.client();
        let answer = client.request(method, params);
        let answer = tokio::time::timeout(Duration::from_secs(120), answer)
            .await
            .map_err(|_| super::acp::AcpError::Rpc {
                code: -32000,
                message: format!("Codex did not answer {method} within 2 minutes."),
                data: Value::Null,
            })??;
        Ok(from_codex(&answer["goal"]))
    }

    /// Sets the goal's status, or a new goal; what Codex answers is the goal it has.
    pub(super) async fn set_goal(
        &self,
        native: &str,
        status: &str,
        objective: Option<&str>,
    ) -> Result<(), super::acp::AcpError> {
        let mut params = json!({"threadId": native, "status": status});
        if let Some(objective) = objective {
            params["objective"] = json!(objective);
        }
        let goal = self.goal_request("thread/goal/set", params).await?;
        self.goals.with(native, |state| state.known = Some(goal));
        Ok(())
    }

    pub(super) async fn clear_goal(&self, native: &str) -> Result<bool, super::acp::AcpError> {
        let answer = self
            .client()
            .request("thread/goal/clear", json!({"threadId": native}))
            .await?;
        self.goals
            .with(native, |state| state.known = Some(Value::Null));
        Ok(answer["cleared"] == true)
    }

    /// Pauses a goal no run works on any more. An unanswered pause keeps nothing waiting.
    pub(super) async fn pause_goal(&self, native: &str, waits_for_wake: bool) -> Vec<Event> {
        let paused = tokio::time::timeout(
            Duration::from_secs(10),
            self.set_goal(native, "paused", None),
        )
        .await;
        match paused {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!("codex: goal not paused: {error}"),
            Err(_) => eprintln!("codex: goal not paused within 10 seconds"),
        }
        if waits_for_wake {
            self.goals.with(native, |goal| {
                goal.paused_for_wake = goal.status() == Some("paused");
            });
        }
        self.goal_update(native)
    }

    /// A Stop pauses the goal that drives the run.
    pub(super) async fn stop_goal(&self, native: &str) {
        self.goals.with(native, |goal| {
            if let Some(activation) = &mut goal.activation {
                activation.stopped = true;
            }
        });
        if self.goals.is_active(native)
            && let Ok(Err(error)) = tokio::time::timeout(
                Duration::from_secs(10),
                self.set_goal(native, "paused", None),
            )
            .await
        {
            eprintln!("codex: goal not paused: {error}");
        }
    }

    /// `activateGoal`'s second half: the first turn runs, so the paused goal starts, unless Codex
    /// found it blocked meanwhile. `before` is the goal as that turn started.
    pub(super) async fn activate_goal(
        &self,
        native: &str,
        before: Option<Value>,
    ) -> Result<(), super::acp::AcpError> {
        let known = self.goals.known(native);
        if self.goals.activation_stopped(native)
            || (known != before && known.is_some_and(|goal| goal["status"] == "blocked"))
        {
            return Ok(());
        }
        self.set_goal(native, "active", None).await?;
        if self.goals.activation_stopped(native) {
            self.set_goal(native, "paused", None).await?;
        }
        Ok(())
    }

    /// `turn/started` for a turn no run owns: while a goal drives it, it is stopped, and the goal
    /// paused unless a run cut off by a restart is about to go on with it.
    pub(super) async fn stop_orphan(
        &self,
        native: &str,
        native_turn_id: &str,
        stopping: bool,
    ) -> Vec<Event> {
        let interrupt = json!({"threadId": native, "turnId": native_turn_id});
        if self.goals.starts_queued_orphan(native, native_turn_id) {
            self.interrupt_orphan(interrupt).await;
            return Vec::new();
        }
        let known = self.goals.with(native, |goal| {
            goal.record.is_some() && (stopping || goal.status() == Some("active"))
        });
        if !known {
            return Vec::new();
        }
        self.goals.set_orphan(native, native_turn_id, false);
        // This turn shows that Codex accepted a load whose run already ended.
        let load = self.goals.with(native, |goal| {
            goal.restart.as_mut().map(|load| {
                load.loaded |= load.ended;
                load.ended
            })
        });
        let events = match load {
            Some(false) if !stopping => Vec::new(),
            Some(true) => self.end_restart_load(native, true).await,
            _ => {
                let paused = self
                    .client()
                    .request(
                        "thread/goal/set",
                        json!({"threadId": native, "status": "paused"}),
                    )
                    .await;
                if let Err(error) = paused {
                    eprintln!("codex: goal not paused: {error}");
                }
                Vec::new()
            }
        };
        self.interrupt_orphan(interrupt).await;
        events
    }

    async fn interrupt_orphan(&self, request: Value) {
        let client = self.client();
        let stopped = client.request("turn/interrupt", request);
        if !matches!(
            tokio::time::timeout(Duration::from_secs(10), stopped).await,
            Ok(Ok(_))
        ) {
            eprintln!("codex: a turn without a run was not stopped");
        }
    }

    /// `endRestartLoad`: the run did not take the goal over, so the goal pauses like it does for a
    /// turn no run owns. A pause that fails keeps an ended load, for the next turn to try again.
    pub(super) async fn end_restart_load(&self, native: &str, run_ended: bool) -> Vec<Event> {
        let loaded = self.goals.with(native, |goal| {
            let loaded = goal.restart.as_ref()?.loaded;
            if !loaded {
                // The goal is not T3's to pause yet.
                match &mut goal.restart {
                    Some(load) if run_ended => load.ended = true,
                    load => *load = None,
                }
            }
            Some(loaded)
        });
        if loaded != Some(true) {
            return Vec::new();
        }
        self.goals.set_quiet(native, true);
        let previous = self.goals.with(native, |goal| goal.recorded());
        let ended = async {
            self.read_goal(native, &previous).await?;
            if self.goals.is_active(native) {
                self.set_goal(native, "paused", None).await?;
            }
            Ok::<(), super::acp::AcpError>(())
        }
        .await;
        self.goals.with(native, |goal| {
            goal.quiet = false;
            if let Err(error) = &ended {
                eprintln!("codex: goal not paused: {error}");
                if let Some(load) = &mut goal.restart {
                    load.ended |= run_ended;
                    if load.ended {
                        return;
                    }
                }
            }
            goal.restart = None;
        });
        self.goal_update(native)
    }

    /// `continuesRestartLoad`: whether this start goes on with the goal of a run a restart cut off.
    /// Any other start on such a load means the run never took the goal over.
    pub(super) async fn continues_restart(
        &self,
        native: &str,
        run_id: &str,
        continuation: bool,
    ) -> Result<(bool, Vec<Event>), String> {
        let (loaded, owns, gave_up) = self.goals.with(native, |goal| {
            let load = goal.restart.as_ref();
            (
                load.is_some(),
                load.is_some_and(|load| load.run_id == run_id),
                load.is_some_and(|load| load.ended && load.loaded),
            )
        });
        if gave_up || (!continuation && !owns) {
            if !loaded {
                return Ok((false, Vec::new()));
            }
            let events = self.end_restart_load(native, false).await;
            if self.goals.with(native, |goal| goal.restart.is_some()) {
                return Err(
                    "Codex did not pause the stopped goal; the new turn was not started.".into(),
                );
            }
            return Ok((false, events));
        }
        if self.goals.known(native).is_none() {
            // A turn Codex started on load must stop before this one.
            let previous = self.goals.with(native, |goal| goal.recorded());
            self.read_goal(native, &previous)
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok((true, self.goal_update(native)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_goal_paused_for_a_wake_survives_a_restart() {
        let paused = json!({"objective": " ship ", "status": "paused", "tokensUsed": -1});
        let mut goal = ThreadGoal::default();
        let recorded = json!({"objective": "ship", "status": "paused", "resumeOnWake": true});
        goal.record = Some(("thread".into(), json!({"goal": recorded})));
        goal.record_goal(from_codex(&paused), &recorded);
        assert!(goal.paused_for_wake);
        let shown = goal.update("codex").unwrap().payload["goal"].clone();
        assert_eq!(shown["resumeOnWake"], true);
        assert_eq!(shown["tokensUsed"], 0);
        assert!(
            goal.update("codex").is_none(),
            "an unchanged goal is not reported again"
        );
        goal.record_goal(
            from_codex(&json!({"objective": "ship", "status": "active"})),
            &recorded,
        );
        assert!(!goal.paused_for_wake);
    }
}
