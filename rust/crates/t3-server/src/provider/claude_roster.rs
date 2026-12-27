//! Claude's background-task roster (`pendingBackgroundTasksByNativeThread`): the shells a turn
//! left running, published on the provider thread as `pendingBackgroundTasks`. Subagents are
//! counted by their own lifecycle, so only `local_bash` tasks are listed.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::claude_adapter::{ClaudeTurn, turn_item_id};
use super::claude_subagents::is_non_subagent_task;
use super::claude_tools::classify;
use super::lock;
use crate::orchestration::sink::Event;
use crate::time::now_iso;

/// Task ids to the tool calls that started them, kept for 64 tasks (`toolUseIdsByTaskId`).
const TOOL_USE_IDS_KEPT: usize = 64;
/// `lastKnownOpaqueTasks` keeps 64 tasks.
const KNOWN_TASKS_KEPT: usize = 64;
/// `LISTED_BACKGROUND_TASK_IDS_MAX`.
pub const LISTED_TASK_IDS_MAX: usize = 256;

#[derive(Default)]
pub struct Roster {
    tasks: Vec<Value>,
    tool_use_ids: Vec<(String, String)>,
    /// `awaitedBackgroundTasksByNativeThread`: tasks the agent waits on. Survives roster
    /// replacement, which rebuilds every entry without the mark.
    awaited: HashSet<String>,
    /// `userActionBackgroundTasksByNativeThread`: awaited tasks only a person can finish.
    user_action: HashSet<String>,
    /// `wakeEligibleBackgroundTasksByNativeThread`: listed tasks whose idle notification still
    /// owes the root a wake. Survives empty roster levels, which can precede the notification.
    wake_eligible: HashSet<String>,
    /// `opaqueBackgroundTaskReplayTombstonesByNativeThread`: notifications held for a wake that
    /// its continuation has not replayed yet.
    tombstones: HashSet<String>,
    /// `lastKnownOpaqueTasks`: roster entries kept for wake attribution after they leave.
    known: Vec<(String, Value)>,
    /// `listedBackgroundTaskIds`: every task id the roster listed, so an unmatched wait can tell
    /// a late call from a made-up id.
    listed: Vec<String>,
    /// `heldTurnNotificationsByNativeThread`: tasks whose notice reached the running turn
    /// after its last tool round, which only a later wake turn carries to the model.
    held: Option<(String, Vec<Value>)>,
    /// `lastProviderThreadByNativeThread.pendingBackgroundTasks`: the list last published.
    last_published: Vec<Value>,
    /// Shared with the session, which reads every frame for it as it arrives.
    pub schedule: super::claude_goals::SharedSchedule,
}

/// `Map.set`: a new key goes last, an existing one keeps its place; the oldest leave past `cap`.
fn set_capped(entries: &mut Vec<(String, Value)>, key: &str, value: Value, cap: usize) {
    match entries.iter_mut().find(|(id, _)| id == key) {
        Some(entry) => entry.1 = value,
        None => entries.push((key.to_owned(), value)),
    }
    if entries.len() > cap {
        let excess = entries.len() - cap;
        entries.drain(..excess);
    }
}

impl Roster {
    /// The published `pendingBackgroundTasks` (`publishedPendingBackgroundTasks` plus
    /// `owedWakeTasksForNativeThread`), remembered as the provider thread's last list.
    pub fn published(&mut self) -> Value {
        let mut tasks: Vec<Value> = self.tasks.iter().map(|task| self.flagged(task)).collect();
        tasks.extend(lock(&self.schedule).pending_task());
        tasks.extend(self.owed());
        self.last_published = tasks.clone();
        Value::Array(tasks)
    }

    /// The published list at a turn's start, whose entries keep the run the store gave them.
    pub fn published_over(&mut self, stored: &Value) -> Value {
        self.published();
        for task in &mut self.last_published {
            let run = stored
                .as_array()
                .into_iter()
                .flatten()
                .find(|known| known["taskId"] == task["taskId"])
                .and_then(|known| known.get("runId"));
            if let Some(run) = run {
                task["runId"] = run.clone();
            }
        }
        Value::Array(self.last_published.clone())
    }

    /// `claudePendingBackgroundTasksFromRoster` for one entry.
    fn flagged(&self, task: &Value) -> Value {
        let id = task["taskId"].as_str().unwrap_or_default();
        if !self.awaited.contains(id) {
            return task.clone();
        }
        let mut task = task.clone();
        task["awaited"] = json!(true);
        if self.user_action.contains(id) {
            task["needsUserAction"] = json!(true);
        }
        task
    }

    fn listed_now(&self, task_id: &str) -> bool {
        self.tasks.iter().any(|task| task["taskId"] == task_id)
    }

    /// `isKnownOpaqueBackgroundTaskOnNativeThread`.
    pub fn known_opaque(&self, task_id: &str) -> bool {
        self.listed_now(task_id)
            || self.wake_eligible.contains(task_id)
            || self.tombstones.contains(task_id)
    }

    /// Its notification was replayed while no turn ran (`opaqueBackgroundTaskReplayTombstones`).
    pub fn replayed(&self, task_id: &str) -> bool {
        self.tombstones.contains(task_id)
    }

    pub fn runs_tasks(&self) -> bool {
        !self.tasks.is_empty()
    }

    /// A Monitor runs, and no wakeup explains the turn Claude just started.
    pub fn runs_monitor(&self) -> bool {
        !lock(&self.schedule).started_turn
            && self.tasks.iter().any(|task| task["kind"] == "monitor")
    }

    /// Shells still listed, or a notice only a later turn carries to the model.
    pub fn has_pending_work(&self) -> bool {
        !self.tasks.is_empty() || self.held.is_some()
    }

    pub fn wake_eligible(&self, task_id: &str) -> bool {
        self.wake_eligible.contains(task_id)
    }

    /// `owedWakeTasksForNativeThread`: tasks that left the roster while their wake is still owed.
    pub fn owed(&self) -> Vec<Value> {
        let held = self.held.iter().flat_map(|(_, tasks)| tasks.iter());
        let mut owed: Vec<Value> = Vec::new();
        for task in self.last_published.iter().chain(held) {
            let id = task["taskId"].as_str().unwrap_or_default();
            if owed.iter().any(|owed| owed["taskId"] == id)
                || self.listed_now(id)
                || !self.known_opaque(id)
            {
                continue;
            }
            // The work ended, so only its wake is owed; nobody has to act any more.
            let mut task = task.clone();
            if let Some(task) = task.as_object_mut() {
                task.remove("needsUserAction");
            }
            owed.push(task);
        }
        owed
    }

    fn tool_use_id(&self, task_id: &str) -> Option<&str> {
        self.tool_use_ids
            .iter()
            .find(|(task, _)| task == task_id)
            .map(|(_, tool)| tool.as_str())
    }

    fn remember(&mut self, task_id: &str, tool_use_id: &str) {
        match self
            .tool_use_ids
            .iter_mut()
            .find(|(task, _)| task == task_id)
        {
            Some(entry) => entry.1 = tool_use_id.to_owned(),
            None => self
                .tool_use_ids
                .push((task_id.to_owned(), tool_use_id.to_owned())),
        }
        if self.tool_use_ids.len() > TOOL_USE_IDS_KEPT {
            self.tool_use_ids.remove(0);
        }
    }

    /// `rememberOpaqueTasks`.
    fn remember_opaque(&mut self, tasks: &[Value]) {
        for task in tasks {
            let id = task["taskId"].as_str().unwrap_or_default();
            set_capped(&mut self.known, id, task.clone(), KNOWN_TASKS_KEPT);
            if !self.listed.iter().any(|listed| listed == id) {
                self.listed.push(id.to_owned());
                if self.listed.len() > LISTED_TASK_IDS_MAX {
                    self.listed.remove(0);
                }
            }
        }
    }

    /// `replacePendingBackgroundTasks`: entries keep what the previous level knew of them.
    fn replace(&mut self, tasks: Vec<Value>) {
        let merged: Vec<Value> = tasks
            .into_iter()
            .map(|task| {
                let id = task["taskId"].clone();
                match self.tasks.iter().find(|previous| previous["taskId"] == id) {
                    Some(Value::Object(previous)) => {
                        let mut merged = previous.clone();
                        if let Value::Object(task) = task {
                            merged.extend(task);
                        }
                        Value::Object(merged)
                    }
                    _ => task,
                }
            })
            .collect();
        self.tasks = merged;
        let tasks = self.tasks.clone();
        self.remember_opaque(&tasks);
        let listed: HashSet<String> = tasks
            .iter()
            .filter_map(|task| task["taskId"].as_str().map(str::to_owned))
            .collect();
        self.wake_eligible.extend(listed.iter().cloned());
        self.awaited.retain(|id| listed.contains(id));
        self.user_action.retain(|id| listed.contains(id));
    }

    /// `upsertPendingBackgroundTask`: a sleep timer or Monitor is awaited from its start.
    fn upsert(&mut self, task: Value) {
        let id = task["taskId"].as_str().unwrap_or_default().to_owned();
        let previous = self.tasks.iter().find(|existing| existing["taskId"] == id);
        let started_wait = if task["kind"] == "monitor" {
            previous.is_none_or(|previous| previous["kind"] != "monitor")
        } else {
            task["kind"] == "command"
                && previous.is_none_or(|previous| previous["command"].is_null())
                && is_sleep_timer(task["command"].as_str())
        };
        match self
            .tasks
            .iter_mut()
            .find(|existing| existing["taskId"] == id)
        {
            Some(existing) => *existing = task.clone(),
            None => self.tasks.push(task.clone()),
        }
        if started_wait {
            self.awaited.insert(id.clone());
        }
        self.remember_opaque(std::slice::from_ref(&task));
        self.wake_eligible.insert(id);
    }

    /// `clearPendingBackgroundTask`: whether the roster listed it.
    fn clear(&mut self, task_id: &str) -> bool {
        let before = self.tasks.len();
        self.tasks.retain(|task| task["taskId"] != task_id);
        self.awaited.remove(task_id);
        self.user_action.remove(task_id);
        self.tasks.len() != before
    }

    /// `opaqueTaskWakeReport`: reads the roster, so call it before the notification clears it.
    pub fn wake_report(&mut self, message: &Value) -> super::notification::Report {
        let task_id = message["task_id"].as_str().unwrap_or_default();
        let task = self
            .tasks
            .iter()
            .find(|task| task["taskId"] == task_id)
            .or_else(|| {
                self.known
                    .iter()
                    .find(|(id, _)| id == task_id)
                    .map(|(_, task)| task)
            })
            .cloned();
        self.known.retain(|(id, _)| id != task_id);
        let outcome = super::claude_wake::task_outcome(message["status"].as_str());
        let label = task
            .as_ref()
            .and_then(|task| task["description"].as_str())
            .map(str::to_owned);
        let kind = match task.as_ref().and_then(|task| task["kind"].as_str()) {
            Some("subagent") => "subagent",
            Some("monitor") => "monitor",
            Some("background_task") => "background_task",
            _ => "command",
        };
        super::notification::Report {
            kind,
            label,
            outcome,
            child_thread_id: task
                .as_ref()
                .and_then(|task| task["childThreadId"].as_str())
                .filter(|_| kind == "subagent")
                .map(str::to_owned),
            exit_code: None,
        }
    }

    /// `consumeWakeEligibilityForBufferedNotification`.
    pub fn consume_wake_eligibility(&mut self, task_id: &str) {
        self.wake_eligible.remove(task_id);
        self.tombstones.insert(task_id.to_owned());
    }

    /// `clearOpaqueBackgroundTaskReplayTombstone`.
    pub fn clear_tombstone(&mut self, task_id: &str) {
        self.tombstones.remove(task_id);
    }

    /// Notifications held for a wake outlive the CLI that sent them.
    pub fn inherit_replayed(&mut self, previous: &mut Self) {
        self.tombstones = std::mem::take(&mut previous.tombstones);
    }

    /// A wake nobody will show takes its finished tasks along, and what another turn than the
    /// running one still held for its next round (`retireOfferedWake`).
    pub fn retire(&mut self, tasks: &HashSet<String>, running_turn: Option<&str>) {
        for id in tasks {
            self.clear(id);
            self.wake_eligible.remove(id);
            self.tombstones.remove(id);
        }
        if self
            .held
            .as_ref()
            .is_some_and(|(turn, _)| Some(turn.as_str()) != running_turn)
        {
            self.release_held();
        }
    }

    /// A turn ended (`finalizeTurn`'s roster step): a notice its last round never carried makes
    /// the task wake-eligible again; a turn that did not complete takes the roster with it.
    pub fn end_turn(&mut self, turn_id: &str, keeps_tasks: bool) {
        match &self.held {
            Some((held_turn, _)) if held_turn != turn_id => self.release_held(),
            Some((_, tasks)) => {
                let ids: Vec<String> = tasks
                    .iter()
                    .filter_map(|task| task["taskId"].as_str().map(str::to_owned))
                    .collect();
                self.wake_eligible.extend(ids);
            }
            None => {}
        }
        if !keeps_tasks {
            lock(&self.schedule).cancel_wakeup();
            self.held = None;
            self.tasks.clear();
            self.awaited.clear();
            self.user_action.clear();
            self.wake_eligible.clear();
            self.tombstones.clear();
        }
    }

    /// `releaseHeldTurnNotifications`.
    fn release_held(&mut self) {
        if let Some((_, tasks)) = self.held.take() {
            for task in tasks {
                if let Some(id) = task["taskId"].as_str() {
                    self.wake_eligible.remove(id);
                }
            }
        }
    }

    /// The next tool round's request carries every notice the running turn held so far.
    pub fn round_carries_held(&mut self, turn_id: &str) {
        if self.held.as_ref().is_some_and(|(held, _)| held == turn_id) {
            self.held = None;
        }
    }

    /// `awaitBackgroundTasks`: marks (or unmarks) listed tasks; the ones it matched and, when
    /// none did, whether a task by that id had ever been listed.
    pub fn await_tasks(
        &mut self,
        task_ids: &[String],
        awaited: bool,
        needs_user_action: bool,
    ) -> (Vec<String>, Option<&'static str>) {
        let mut matched: Vec<String> = Vec::new();
        for id in task_ids {
            if self.listed_now(id) && !matched.contains(id) {
                matched.push(id.clone());
            }
        }
        if matched.is_empty() {
            if task_ids.iter().any(|id| self.listed.contains(id)) {
                return (matched, Some("finished"));
            }
            // A full history has dropped ids, so an absent one may still have been listed.
            return (
                matched,
                (self.listed.len() < LISTED_TASK_IDS_MAX).then_some("never_listed"),
            );
        }
        for id in &matched {
            if awaited {
                self.awaited.insert(id.clone());
            } else {
                self.awaited.remove(id);
            }
            if awaited && needs_user_action {
                self.user_action.insert(id.clone());
            } else {
                self.user_action.remove(id);
            }
        }
        (matched, None)
    }
}

const SLEEP_LITERAL: &str = r"\.?[0-9][A-Za-z0-9_.]*";

/// `CLAUDE_SLEEP_TIMER_START`: GNU sleep sums several durations (`sleep 1m 30s`).
fn sleep_timer_start() -> &'static regex::Regex {
    static START: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    START.get_or_init(|| {
        let duration = format!(
            r"(?:{SLEEP_LITERAL}|\$\(\([0-9\s+*/%-]+\)\)|\$\{{[A-Za-z0-9_]+(?::?[-=][0-9][A-Za-z0-9_.]*)?\}}|\$[A-Za-z0-9_]+)"
        );
        let operand = format!(r#"(?:{duration}|"{duration}"|'{SLEEP_LITERAL}')"#);
        regex::Regex::new(&format!(
            r"\A[ \t\n]*sleep(?:[ \t]+{operand})+[ \t]*(?:\z|;|&&|\n)"
        ))
        .expect("sleep timer pattern")
    })
}

/// `CLAUDE_SLEEP_TIMER_REPORT`: bash separates words only with spaces and tabs.
fn sleep_timer_report() -> &'static regex::Regex {
    static REPORT: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    REPORT.get_or_init(|| {
        regex::Regex::new(r"\A[ \t]*(?:\z|(?:date|echo|printf|true|:)(?:[ \t]|\z))")
            .expect("sleep report pattern")
    })
}

/// `isClaudeSleepTimer`: a background command that only sleeps for a finite time, then at most
/// prints the time or a note, is a timer the agent set to check back. Any other step
/// (`sleep 5 && npm run dev`) may never end.
pub fn is_sleep_timer(command: Option<&str>) -> bool {
    let Some(command) = command else {
        return false;
    };
    let Some(start) = sleep_timer_start().find(command) else {
        return false;
    };
    split_sleep_timer_steps(&command[start.end()..])
        .is_some_and(|steps| steps.iter().all(|step| sleep_timer_report().is_match(step)))
}

/// `splitClaudeSleepTimerSteps`: splits at unquoted `;`, `&&` and newlines, and gives up on
/// anything that could run or hide another command.
fn split_sleep_timer_steps(tail: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = tail.chars().collect();
    let mut steps = Vec::new();
    let mut step = String::new();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let char = chars[index];
        let next = chars.get(index + 1).copied();
        if quote == Some('\'') {
            if char == '\'' {
                quote = None;
            }
            step.push(char);
            index += 1;
            continue;
        }
        if char == '\\' {
            let next = next?;
            step.push(char);
            step.push(next);
            index += 2;
            continue;
        }
        if char == '`' || (char == '$' && next.is_some_and(|next| "({'\"".contains(next))) {
            return None;
        }
        if quote == Some('"') {
            if char == '"' {
                quote = None;
            }
            step.push(char);
            index += 1;
            continue;
        }
        if char == '\'' || char == '"' {
            quote = Some(char);
        } else if char == ';' || char == '\n' || (char == '&' && next == Some('&')) {
            steps.push(std::mem::take(&mut step));
            index += if char == '&' { 2 } else { 1 };
            continue;
        } else if if char == '&' {
            next != Some('>') && (index == 0 || chars[index - 1] != '>')
        } else {
            "|()<#".contains(char)
        } {
            return None;
        }
        step.push(char);
        index += 1;
    }
    if quote.is_some() {
        return None;
    }
    steps.push(step);
    Some(steps)
}

/// `claudePendingBackgroundTask`.
fn pending_task(
    task_id: &str,
    monitor: bool,
    description: Option<&str>,
    parent_task_id: &Value,
    tool_use_id: Option<&str>,
) -> Map<String, Value> {
    let mut task = Map::new();
    task.insert("taskId".into(), json!(task_id));
    task.insert(
        "kind".into(),
        json!(if monitor { "monitor" } else { "command" }),
    );
    if let Some(description) = description.filter(|d| !d.trim().is_empty()) {
        task.insert("description".into(), json!(description));
    }
    if let Some(parent) = parent_task_id.as_str().filter(|p| !p.trim().is_empty()) {
        task.insert("parentTaskId".into(), json!(parent));
    }
    if let Some(tool_use_id) = tool_use_id {
        task.insert("nativeItemId".into(), json!(tool_use_id));
    }
    task
}

impl ClaudeTurn {
    /// `backgroundTaskLaunch`: the command a shell task runs and the tool call that started it.
    fn task_launch(&self, tool_use_id: Option<&str>) -> (Map<String, Value>, bool) {
        let launch = tool_use_id.and_then(|id| {
            self.tools
                .get(id)
                .or_else(|| self.subagents.tool_calls.get(id))
                .map(|tool| (id, tool))
        });
        let Some((id, tool)) = launch else {
            return (Map::new(), false);
        };
        let monitor = tool.name == "Monitor";
        let command = (classify(&tool.name).0 == "command_execution" || monitor)
            .then(|| tool.input["command"].as_str())
            .flatten()
            .filter(|command| !command.trim().is_empty());
        let mut fields = Map::new();
        if let Some(command) = command {
            fields.insert("command".into(), json!(command));
            fields.insert("itemId".into(), json!(turn_item_id(id)));
            let source = tool
                .child
                .as_ref()
                .map_or(&self.ctx.thread_id, |(thread, _)| thread);
            fields.insert("sourceThreadId".into(), json!(source));
        }
        (fields, monitor)
    }

    /// `applyBackgroundTaskRosterMessage`, while a turn runs or (settled) while none does.
    pub(crate) fn on_roster_frame(&mut self, message: &Value) -> Vec<Event> {
        let task_id = message["task_id"].as_str().unwrap_or_default();
        let changed = match message["subtype"].as_str() {
            Some("background_tasks_changed") => {
                let Some(entries) = message["tasks"].as_array() else {
                    return Vec::new();
                };
                let mut next = Vec::new();
                for entry in entries {
                    let Some(id) = entry["task_id"].as_str().filter(|id| !id.is_empty()) else {
                        continue;
                    };
                    if entry["task_type"] != "local_bash" {
                        continue;
                    }
                    let roster = &self.subagents.roster;
                    let tool_use_id = roster.tool_use_id(id).map(str::to_owned).or_else(|| {
                        roster
                            .tasks
                            .iter()
                            .find(|task| task["taskId"] == id)
                            .and_then(|task| task["nativeItemId"].as_str().map(str::to_owned))
                    });
                    let was_monitor = roster
                        .tasks
                        .iter()
                        .any(|task| task["taskId"] == id && task["kind"] == "monitor");
                    let (mut fields, monitor) = self.task_launch(tool_use_id.as_deref());
                    fields.extend(pending_task(
                        id,
                        monitor || was_monitor,
                        entry["description"].as_str(),
                        &entry["parent_task_id"],
                        tool_use_id.as_deref(),
                    ));
                    next.push(Value::Object(fields));
                }
                self.subagents.roster.replace(next);
                true
            }
            Some("task_started") if is_non_subagent_task(message) => {
                let tool_use_id = message["tool_use_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty());
                if let Some(tool_use_id) = tool_use_id {
                    self.subagents.roster.remember(task_id, tool_use_id);
                }
                if message["is_backgrounded"] == false {
                    return Vec::new();
                }
                let (mut fields, monitor) = self.task_launch(message["tool_use_id"].as_str());
                fields.extend(pending_task(
                    task_id,
                    monitor,
                    message["description"].as_str(),
                    &message["parent_task_id"],
                    tool_use_id,
                ));
                self.subagents.roster.upsert(Value::Object(fields));
                true
            }
            Some("task_notification") => {
                let turn_id = self.ctx.provider_turn_id();
                let roster = &mut self.subagents.roster;
                roster.tool_use_ids.retain(|(task, _)| task != task_id);
                // A notice the running turn reads after its last tool round reaches the model
                // only in a wake turn Claude starts after `result`.
                let notified = (!self.settled && roster.wake_eligible(task_id))
                    .then(|| {
                        roster
                            .tasks
                            .iter()
                            .find(|task| task["taskId"] == task_id)
                            .or_else(|| {
                                roster
                                    .last_published
                                    .iter()
                                    .find(|task| task["taskId"] == task_id)
                            })
                            .cloned()
                    })
                    .flatten();
                let removed = roster.clear(task_id);
                roster.wake_eligible.remove(task_id);
                if let Some(task) = notified {
                    match &mut roster.held {
                        Some((held_turn, tasks)) if *held_turn == turn_id => {
                            match tasks
                                .iter_mut()
                                .find(|held| held["taskId"] == task["taskId"])
                            {
                                Some(held) => *held = task,
                                None => tasks.push(task),
                            }
                        }
                        _ => {
                            roster.release_held();
                            roster.held = Some((turn_id, vec![task]));
                        }
                    }
                }
                removed
            }
            _ => false,
        };
        if !changed {
            return Vec::new();
        }
        self.roster_update()
    }

    /// The provider thread as last published (`persistAttachmentBudget`).
    pub(crate) fn current_thread(&mut self) -> Event {
        self.provider_thread["updatedAt"] = json!(now_iso());
        let root = self.ctx.root_node_id.clone();
        let thread = self.provider_thread.clone();
        self.event("provider-thread.updated", Some(&root), thread)
    }

    /// `emitRosterUpdate`: the provider thread with the roster as it is now.
    pub(crate) fn roster_update(&mut self) -> Vec<Event> {
        let mut thread = self.provider_thread.clone();
        // With no turn running the thread is idle (`emitRosterUpdate`).
        if self.settled {
            thread["status"] = json!("idle");
        } else if thread["status"] == "idle" {
            thread["status"] = json!("active");
        }
        thread["providerSessionId"] = json!(self.ctx.provider_session_id);
        thread["pendingBackgroundTasks"] = self.subagents.roster.published();
        thread["updatedAt"] = json!(now_iso());
        let thread = crate::orchestration::commands::canonical_provider_thread(thread);
        self.provider_thread = thread.clone();
        let root = self.ctx.root_node_id.clone();
        vec![self.event("provider-thread.updated", Some(&root), thread)]
    }
}
