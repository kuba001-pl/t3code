//! What the Subagents surface shows (`threadSubagents.ts`, `subagentRuntime.ts`,
//! `subagentDisplay.ts`): the thread's subagents over all turns, active ones first, with their own
//! subagents nested under them and workflows broken into phases.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use serde_json::Value;
use t3_client::t3_protocol::common::{RunStatus, ThreadId};
use t3_client::t3_protocol::shell::ThreadShell;
use t3_client::t3_protocol::thread::Run;

use crate::time::{iso_from_ms, parse_iso_ms};

/// A workflow step's agent (`RuntimeSubagent` of kind `workflow_agent`).
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub title: String,
    pub status: &'static str,
    pub detail: Option<String>,
    pub model: Option<String>,
    pub thread: Option<ThreadId>,
    pub timing: Timing,
    phase: Option<i64>,
    index: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Phase {
    pub index: i64,
    pub title: String,
    pub members: Vec<Member>,
    pub running: bool,
    pub settled: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Workflow {
    pub phases: Vec<Phase>,
    pub loose: Vec<Member>,
}

impl Workflow {
    pub fn members(&self) -> impl Iterator<Item = &Member> {
        self.phases
            .iter()
            .flat_map(|phase| &phase.members)
            .chain(&self.loose)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timing {
    pub live: bool,
    pub started: Option<i64>,
    pub ended: Option<i64>,
}

impl Timing {
    /// `deriveSubagentElapsedMs`, in the compact form of `AgentElapsed`.
    pub fn label(&self, now: i64) -> Option<String> {
        let end = if self.live { now } else { self.ended? };
        let seconds = (end - self.started?).max(0) / 1000;
        let minutes = seconds / 60;
        Some(match minutes {
            0 => meant!(0x4ece_402a_b422_12cd, "{seconds}s", seconds),
            1..60 => meant!(0xd982_aa7a_55f9_24d6, "{minutes}m", minutes),
            60..600 => meant!(
                0xbd43_ef78_050f_c7b2,
                "{hours}h {minutes}m",
                hours = minutes / 60,
                minutes = format!("{:02}", minutes % 60)
            ),
            _ => meant!(0x2880_31de_c534_31e0, "{hours}h", hours = minutes / 60),
        })
    }
}

/// How Stop reaches a row (`OverviewSubagentStopTarget`).
#[derive(Clone, Debug, PartialEq)]
pub enum Stop {
    Workflow { subagent: String },
    Subagent(Value),
    Thread(ThreadId),
}

/// `ThreadSubagentOverviewRow`.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub key: String,
    pub depth: usize,
    pub thread: Option<ThreadId>,
    /// The subagent as its parent recorded it, once settled brought up to date from its thread.
    pub agent: Option<Value>,
    pub status: &'static str,
    pub active: bool,
    pub subtree_active: bool,
    pub children: usize,
    pub timing: Timing,
    pub updated: Option<String>,
    pub workflow: Option<Workflow>,
    pub stop: Option<Stop>,
    sort: i64,
}

#[derive(Default)]
pub struct Overview {
    pub rows: Vec<Row>,
    /// The subagents of workflow members, by the member's thread.
    pub descendants: HashMap<ThreadId, Vec<Row>>,
    pub statuses: Vec<&'static str>,
}

pub fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// `normalizeSubagentStatus`.
pub fn normalize(status: &str) -> &'static str {
    match status {
        "preparing" | "starting" | "queued" | "pending" => "pending",
        "running" | "in_progress" => "running",
        "waiting" | "blocked" => "waiting",
        "completed" => "completed",
        "failed" | "error" => "failed",
        "cancelled" => "cancelled",
        "interrupted" | "rolled_back" => "interrupted",
        _ => "idle",
    }
}

/// `isOrchestrationV2WorkActive`.
pub fn is_active(status: &str) -> bool {
    matches!(status, "pending" | "running" | "waiting")
}

pub fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

/// `threadRelationshipStatusLabel`.
pub fn status_label(status: &str) -> &'static str {
    use crate::i18n::meaning;
    match status {
        "running" => meaning(0x9d59_19ee_0862_8e3e, "Running"),
        "pending" => meaning(0xe5a4_15ec_6e61_34ad, "Queued"),
        "waiting" => meaning(0xf138_564b_2bda_6c10, "Waiting"),
        "completed" => meaning(0x3016_661c_afa0_b0f7, "Done"),
        "failed" => meaning(0xaf20_2eef_5077_95c9, "Failed"),
        "cancelled" | "interrupted" => meaning(0x3607_65e3_facc_6595, "Stopped"),
        _ => meaning(0x63cb_a75f_47f3_e20a, "Idle"),
    }
}

pub fn run_status(shell: &ThreadShell) -> String {
    let status = serde_json::to_value(shell.status).unwrap_or_default();
    status.as_str().unwrap_or_default().to_owned()
}

fn shell_status(shell: &ThreadShell) -> &'static str {
    match shell.activity_run_status.as_ref().and_then(Option::as_ref) {
        Some(status) => normalize(status),
        None => normalize(&run_status(shell)),
    }
}

/// The status of a subagent's row in the lineage (`buildThreadRelationshipGraph`): its thread's
/// once that ran, so a failed task whose thread went on is not failed there.
pub fn relation_status(
    agent: Option<&Value>,
    child: Option<&ThreadShell>,
    own: &'static str,
) -> &'static str {
    let (Some(agent), Some(child)) = (agent, child) else {
        return own;
    };
    let status = text(agent, "status");
    let live = child
        .activity_run_status
        .as_ref()
        .is_some_and(Option::is_some);
    if live || (child.latest_run_id.is_some() && !is_active(status)) {
        shell_status(child)
    } else {
        normalize(status)
    }
}

fn shell_at(shell: &ThreadShell, key: &str) -> Option<i64> {
    parse_iso_ms(shell.extra.get(key)?.as_str()?)
}

fn at(agent: &Value, key: &str) -> Option<i64> {
    parse_iso_ms(agent[key].as_str()?)
}

pub fn child_thread(agent: &Value) -> Option<ThreadId> {
    agent["childThreadId"].as_str().map(ThreadId::from)
}

fn named_threads(agent: &Value) -> impl Iterator<Item = ThreadId> {
    let members = agent["workflow"]["agents"].as_array().into_iter().flatten();
    child_thread(agent)
        .into_iter()
        .chain(members.filter_map(child_thread))
}

/// `partitionProjectionSubagents`: the subagents of runs that still stand, and the threads only
/// rolled-back runs name.
pub fn standing<'a>(runs: &[Run], agents: &'a [Value]) -> (Vec<&'a Value>, HashSet<ThreadId>) {
    let rolled_back: HashSet<&str> = runs
        .iter()
        .filter(|run| run.status == RunStatus::RolledBack)
        .map(|run| run.id.as_ref())
        .collect();
    let (gone, kept): (Vec<&Value>, Vec<&Value>) = agents
        .iter()
        .partition(|agent| rolled_back.contains(text(agent, "runId")));
    let mut dropped: HashSet<ThreadId> = gone.into_iter().flat_map(named_threads).collect();
    for thread in kept.iter().copied().flat_map(named_threads) {
        dropped.remove(&thread);
    }
    (kept, dropped)
}

fn is_subagent_of(shell: &ThreadShell, parent: &ThreadId) -> bool {
    shell.lineage.parent_thread_id.as_ref() == Some(parent)
        && shell.lineage.relationship_to_parent.as_deref() == Some("subagent")
        && !shell.is_side_chat()
        && shell.id != *parent
}

/// The subagents under `thread`, at any depth (`useDescendantSubagentShells`).
pub fn descendants<'a>(
    thread: &ThreadId,
    shells: impl Iterator<Item = &'a ThreadShell>,
) -> Vec<&'a ThreadShell> {
    let mut rest: Vec<&ThreadShell> = shells
        .filter(|shell| {
            let parent = shell.lineage.parent_thread_id.as_ref();
            parent.is_some_and(|parent| is_subagent_of(shell, parent))
        })
        .collect();
    let mut found: Vec<&ThreadShell> = Vec::new();
    let mut parents = vec![thread];
    while !parents.is_empty() {
        let (next, left) = rest.into_iter().partition(|shell| {
            let parent = shell.lineage.parent_thread_id.as_ref();
            parent.is_some_and(|parent| parents.contains(&parent))
        });
        rest = left;
        let next: Vec<&ThreadShell> = next;
        parents = next.iter().map(|shell| &shell.id).collect();
        found.extend(next);
    }
    found
}

/// The thread, or a subagent under it, waits on the user.
pub fn asks(shell: &ThreadShell) -> bool {
    let below = shell.extra.get("pendingSubagentRequest");
    let own = shell.pending_runtime_request.as_ref();
    below.is_some_and(Value::is_string)
        || own.is_some_and(|request| {
            !matches!(request.kind.as_str(), "dynamic_tool_call" | "auth_refresh")
        })
}

pub fn shell_active(shell: &ThreadShell) -> bool {
    is_active(shell_status(shell))
}

/// Whether any of the thread's own subagents still works.
pub fn any_active(runs: &[Run], agents: &[Value]) -> bool {
    let (kept, _) = standing(runs, agents);
    kept.iter().any(|agent| is_active(text(agent, "status")))
}

/// `hasAnyThreadSubagents`.
pub fn has_any<'a>(
    thread: &ThreadId,
    runs: &[Run],
    agents: &[Value],
    mut shells: impl Iterator<Item = &'a ThreadShell>,
) -> bool {
    let (kept, dropped) = standing(runs, agents);
    !kept.is_empty()
        || shells.any(|shell| is_subagent_of(shell, thread) && !dropped.contains(&shell.id))
}

/// `selectLatestSubagentsByChildThread`: a follow-up replaces the subagent it continues.
fn latest_by_thread<'a>(agents: &[&'a Value]) -> Vec<(ThreadId, &'a Value)> {
    let running = |agent: &Value| {
        let status = text(agent, "status");
        status != "pending" && is_active(status)
    };
    let order = |agent: &Value| at(agent, "startedAt").or_else(|| at(agent, "updatedAt"));
    let mut latest: Vec<(ThreadId, &Value)> = Vec::new();
    for agent in agents {
        let Some(thread) = child_thread(agent) else {
            continue;
        };
        match latest.iter_mut().find(|(known, _)| *known == thread) {
            None => latest.push((thread, agent)),
            Some((_, previous)) => {
                let replaces = match (running(previous), running(agent)) {
                    (true, false) => false,
                    (false, true) => true,
                    _ => order(agent) >= order(previous),
                };
                if replaces {
                    *previous = agent;
                }
            }
        }
    }
    latest
}

/// `isPreferredRemoteSubagent`: one row per task on a linked environment.
fn latest_remote<'a>(agents: &[&'a Value]) -> Vec<(String, &'a Value)> {
    let rank = |agent: &Value| {
        let status = normalize(text(agent, "status"));
        let work = match status {
            "pending" => 1,
            _ if is_active(status) => 2,
            _ => 0,
        };
        let updated = at(agent, "updatedAt");
        let started = at(agent, "startedAt").or(updated);
        (work, started, updated, text(agent, "id").to_owned())
    };
    let mut latest: Vec<(String, &Value)> = Vec::new();
    for agent in agents {
        let remote = &agent["remoteChild"];
        if child_thread(agent).is_some() || remote.is_null() {
            continue;
        }
        let key = format!(
            "{}:{}",
            text(remote, "environmentId"),
            text(remote, "threadId")
        );
        match latest.iter_mut().find(|(known, _)| *known == key) {
            None => latest.push((key, agent)),
            Some((_, current)) if rank(agent) >= rank(current) => *current = agent,
            Some(_) => {}
        }
    }
    latest
}

/// `reconcileProjectedSubagentWithShell`: a settled subagent whose thread ran again since.
fn reconcile(agent: &Value, shell: Option<&ThreadShell>) -> Value {
    let Some(shell) = shell else {
        return agent.clone();
    };
    if !agent["workflow"].is_null() || is_active(text(agent, "status")) {
        return agent.clone();
    }
    let run = run_status(shell);
    let live = shell
        .activity_run_status
        .clone()
        .flatten()
        .or_else(|| (run == "queued").then(|| run.clone()));
    let seen = ["completedAt", "updatedAt", "startedAt"]
        .iter()
        .find_map(|key| at(agent, key))
        .unwrap_or_default();
    let latest = shell_at(shell, "latestRunRequestedAt").max(shell_at(shell, "latestRunStartedAt"));
    if live.is_none() && latest.is_none_or(|latest| latest <= seen) {
        return agent.clone();
    }
    let started = if live.is_some() {
        shell_at(shell, "activityRunStartedAt")
    } else {
        shell_at(shell, "latestRunStartedAt")
    };
    let completed = shell_at(shell, "latestRunCompletedAt").filter(|_| live.is_none());
    let mut next = agent.clone();
    next["status"] = normalize(live.as_deref().unwrap_or(&run)).into();
    next["startedAt"] = started.map(iso_from_ms).into();
    next["completedAt"] = completed.map(iso_from_ms).into();
    if let Some(updated) = completed.or(started) {
        next["updatedAt"] = iso_from_ms(updated).into();
    }
    next["result"] = Value::Null;
    if let Some(fields) = next.as_object_mut() {
        fields.remove("progress");
    }
    next
}

/// `resolveOverviewSubagentStopTarget`.
fn stop_target(agent: Option<&Value>, shell: Option<&ThreadShell>, active: bool) -> Option<Stop> {
    if let Some(agent) = agent {
        let claude = agent["driver"] == "claudeAgent";
        let native = agent["origin"] == "provider_native";
        let task = &agent["nativeTaskRef"];
        let named = task["nativeId"].as_str().is_some_and(|id| !id.is_empty());
        if is_active(text(agent, "status")) {
            if !agent["workflow"].is_null() {
                let stoppable = agent["status"] == "running" && native && claude && named;
                return stoppable.then(|| Stop::Workflow {
                    subagent: text(agent, "id").to_owned(),
                });
            }
            let owned = agent["origin"] == "app_owned" && child_thread(agent).is_some();
            let strong = task["strength"] == "strong" && named && agent["runId"].is_string();
            if owned || (native && claude && strong) {
                return Some(Stop::Subagent(agent.clone()));
            }
        }
        if native {
            return None;
        }
    }
    let shell = shell.filter(|_| active)?;
    let source = serde_json::to_value(shell.creation_source).unwrap_or_default();
    let owned = shell.lineage.relationship_to_parent.as_deref() == Some("subagent")
        && !shell.is_side_chat()
        && source != "provider";
    owned.then(|| Stop::Thread(shell.id.clone()))
}

/// `workflowMembersToRuntime` and `deriveWorkflowGroups`.
fn workflow(agent: &Value) -> Option<Workflow> {
    let source = agent
        .get("workflow")
        .filter(|workflow| !workflow.is_null())?;
    let own = text(agent, "status");
    let mut members: Vec<Member> = source["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|member| {
            let status = match text(member, "state") {
                "queued" | "running" if is_terminal(own) => normalize(own),
                "queued" => "pending",
                state => normalize(state),
            };
            let started = member["startedAt"].as_i64();
            let ended = is_terminal(status).then(|| {
                let ran = started.zip(member["durationMs"].as_i64());
                member["completedAt"]
                    .as_i64()
                    .or(ran.map(|(started, ran)| started + ran))
                    .or_else(|| at(agent, "completedAt"))
            });
            let detail = if is_terminal(status) {
                member["result"].as_str().or(member["prompt"].as_str())
            } else {
                member["prompt"].as_str()
            };
            Member {
                title: text(member, "label").to_owned(),
                status,
                detail: detail.and_then(card_detail),
                model: member["model"].as_str().map(str::to_owned),
                thread: child_thread(member),
                timing: Timing {
                    live: is_active(status),
                    started,
                    ended: ended.flatten(),
                },
                phase: member["phaseIndex"].as_i64(),
                index: member["index"].as_i64().unwrap_or_default(),
            }
        })
        .collect();
    members.sort_by_key(|member| member.index);
    // Members seed the titles; the declared plan, which lags behind them, then names its own.
    let mut titles: std::collections::BTreeMap<i64, String> = std::collections::BTreeMap::new();
    for member in source["agents"].as_array().into_iter().flatten() {
        if let Some(index) = member["phaseIndex"].as_i64() {
            match member["phaseTitle"].as_str() {
                Some(title) => {
                    titles.insert(index, title.to_owned());
                }
                None => {
                    titles
                        .entry(index)
                        .or_insert_with(|| tr!("Phase {number}", number = index + 1));
                }
            }
        }
    }
    for phase in source["phases"].as_array().into_iter().flatten() {
        if let (Some(index), Some(title)) = (phase["index"].as_i64(), phase["title"].as_str()) {
            titles.insert(index, title.to_owned());
        }
    }
    let phases = titles
        .into_iter()
        .map(|(index, title)| {
            let own = members.iter().filter(|member| member.phase == Some(index));
            let members: Vec<Member> = own.cloned().collect();
            Phase {
                index,
                title,
                running: members
                    .iter()
                    .any(|member| is_active(member.status) || member.status == "idle"),
                settled: members.iter().filter(|m| is_terminal(m.status)).count(),
                members,
            }
        })
        .collect();
    let loose = members.into_iter().filter(|member| member.phase.is_none());
    Some(Workflow {
        phases,
        loose: loose.collect(),
    })
}

/// `phaseElapsed`.
pub fn phase_timing(phase: &Phase) -> Timing {
    let started = phase.members.iter().filter_map(|m| m.timing.started).min();
    let ended = phase.members.iter().filter_map(|m| m.timing.ended).max();
    Timing {
        live: phase.running,
        started,
        ended: ended.filter(|_| !phase.running),
    }
}

struct Tree<'a> {
    shells: &'a HashMap<ThreadId, &'a ThreadShell>,
    children: HashMap<&'a ThreadId, Vec<&'a ThreadShell>>,
    visited: HashSet<ThreadId>,
}

impl Tree<'_> {
    /// The row and everything below it, already flat; siblings are ordered here.
    fn node(
        &mut self,
        key: String,
        depth: usize,
        thread: Option<ThreadId>,
        agent: Option<&Value>,
    ) -> Vec<Row> {
        let shell = thread.as_ref().and_then(|id| self.shells.get(id)).copied();
        let workflow = agent.and_then(workflow);
        let agent_now = agent.map(|agent| reconcile(agent, shell));
        let status = match (&agent_now, shell) {
            (Some(agent), _) => normalize(text(agent, "status")),
            (None, Some(shell)) => shell_status(shell),
            (None, None) => "idle",
        };
        let active = is_active(status);
        let from_shell = |key: &str| shell.and_then(|shell| shell_at(shell, key));
        let created = shell.and_then(|shell| parse_iso_ms(&shell.created_at));
        let started = match &agent_now {
            Some(agent) => at(agent, "startedAt"),
            None if active => from_shell("activityRunStartedAt"),
            None => from_shell("latestRunStartedAt").or(created),
        };
        let ended = match &agent_now {
            _ if active => None,
            Some(agent) => at(agent, "completedAt"),
            None => from_shell("latestRunCompletedAt"),
        };
        let agent_updated = agent_now.as_ref().and_then(|agent| at(agent, "updatedAt"));
        let shell_updated = shell.and_then(|shell| parse_iso_ms(&shell.updated_at));
        let updated = shell_updated.or(ended).or(agent_updated).or(started);
        let below = match thread.clone() {
            Some(thread) => {
                self.visited.insert(thread.clone());
                self.nested(&thread, depth + 1)
            }
            None => Vec::new(),
        };
        let row = Row {
            key,
            depth,
            status,
            active,
            subtree_active: active || below.iter().any(|node| node[0].subtree_active),
            children: below.len(),
            timing: Timing {
                live: active,
                started,
                ended,
            },
            updated: updated.map(iso_from_ms),
            stop: stop_target(agent, shell, active),
            sort: [started, ended, agent_updated, shell_updated, created]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or_default(),
            workflow,
            agent: agent_now,
            thread,
        };
        std::iter::once(row)
            .chain(below.into_iter().flatten())
            .collect()
    }

    fn nested(&mut self, parent: &ThreadId, depth: usize) -> Vec<Vec<Row>> {
        let children = self.children.get(parent).cloned().unwrap_or_default();
        let mut nodes = Vec::new();
        for shell in children {
            if !self.visited.contains(&shell.id) {
                let key = format!("thread:{}", shell.id);
                nodes.push(self.node(key, depth, Some(shell.id.clone()), None));
            }
        }
        sort(&mut nodes);
        nodes
    }
}

/// `compareOverviewNodes`: live work first, then the newest.
fn sort(nodes: &mut [Vec<Row>]) {
    nodes.sort_by_cached_key(|node| {
        let row = &node[0];
        (!row.subtree_active, Reverse(row.sort), row.key.clone())
    });
}

/// `deriveThreadSubagentsOverview`.
pub fn overview<'a>(
    thread: &ThreadId,
    runs: &[Run],
    agents: &[Value],
    shells: impl Iterator<Item = &'a ThreadShell>,
) -> Overview {
    let (kept, dropped) = standing(runs, agents);
    let shells: HashMap<ThreadId, &ThreadShell> =
        shells.map(|shell| (shell.id.clone(), shell)).collect();
    let mut children: HashMap<&ThreadId, Vec<&ThreadShell>> = HashMap::new();
    for shell in shells.values() {
        if let Some(parent) = &shell.lineage.parent_thread_id
            && is_subagent_of(shell, parent)
        {
            children.entry(parent).or_default().push(shell);
        }
    }
    let latest = latest_by_thread(&kept);
    let members: HashSet<ThreadId> = kept
        .iter()
        .filter_map(|agent| workflow(agent))
        .flat_map(|workflow| {
            let threads: Vec<ThreadId> = workflow
                .members()
                .filter_map(|m| m.thread.clone())
                .collect();
            threads
        })
        .collect();
    let mut tree = Tree {
        shells: &shells,
        children,
        visited: members.iter().cloned().chain([thread.clone()]).collect(),
    };

    let mut nodes = Vec::new();
    for (child, agent) in latest {
        if !tree.visited.contains(&child) {
            nodes.push(tree.node(format!("thread:{child}"), 0, Some(child), Some(agent)));
        }
    }
    for shell in tree.children.get(thread).cloned().unwrap_or_default() {
        if !tree.visited.contains(&shell.id) && !dropped.contains(&shell.id) {
            nodes.push(tree.node(
                format!("thread:{}", shell.id),
                0,
                Some(shell.id.clone()),
                None,
            ));
        }
    }
    for (key, agent) in latest_remote(&kept) {
        nodes.push(tree.node(format!("remote:{key}"), 0, None, Some(agent)));
    }
    for agent in &kept {
        if child_thread(agent).is_none() && agent["remoteChild"].is_null() {
            let key = format!("subagent:{}", text(agent, "id"));
            nodes.push(tree.node(key, 0, None, Some(agent)));
        }
    }

    let mut descendants: HashMap<ThreadId, Vec<Row>> = HashMap::new();
    for member in members {
        let nested: Vec<Row> = tree.nested(&member, 1).into_iter().flatten().collect();
        if !nested.is_empty() {
            descendants.insert(member, nested);
        }
    }
    // `activeWorkflowMemberStatus`: a workflow whose steps still run is not over.
    let member_status = |workflow: &Workflow| {
        let statuses = workflow
            .members()
            .filter_map(|member| shells.get(member.thread.as_ref()?))
            .map(|shell| shell_status(shell))
            .filter(|status| is_active(status));
        statuses.max_by_key(|status| u8::from(*status != "pending"))
    };
    for node in &mut nodes {
        let row = &mut node[0];
        if let Some(workflow) = row.workflow.as_ref().filter(|_| !row.subtree_active) {
            row.subtree_active = member_status(workflow).is_some()
                || workflow.members().any(|member| {
                    let below = member.thread.as_ref().and_then(|id| descendants.get(id));
                    below.is_some_and(|rows| rows.iter().any(|row| row.subtree_active))
                });
        }
    }
    sort(&mut nodes);
    let rows: Vec<Row> = nodes.into_iter().flatten().collect();
    let statuses = rows
        .iter()
        .chain(descendants.values().flatten())
        .map(|row| {
            let steps = row.workflow.as_ref().filter(|_| !row.active);
            steps.and_then(member_status).unwrap_or(row.status)
        })
        .collect();
    Overview {
        rows,
        descendants,
        statuses,
    }
}

/// `summarizeSubagentStatuses`.
pub fn summary(statuses: &[&'static str]) -> String {
    let kind = |status: &str| match status {
        "pending" | "running" | "waiting" => "working",
        "completed" => "done",
        "failed" => "failed",
        "idle" => "idle",
        _ => "stopped",
    };
    ["working", "done", "failed", "stopped", "idle"]
        .into_iter()
        .filter_map(|name| {
            let count = statuses
                .iter()
                .filter(|status| kind(status) == name)
                .count();
            (count > 0).then(|| format!("{count} {name}"))
        })
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

/// `formatSubagentDisplayTitle`.
pub fn display_title(title: &str) -> String {
    const PREFIX: &str = "subagent:";
    let title = match title.get(..PREFIX.len()) {
        Some(head) if head.eq_ignore_ascii_case(PREFIX) => title[PREFIX.len()..].trim_start(),
        _ => title,
    };
    let Some(path) = title.strip_prefix("/root/") else {
        return title.to_owned();
    };
    let name = path
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let words: Vec<String> = name
        .split(|c: char| c == '_' || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut letters = word.chars();
            let first = letters.next().into_iter().flat_map(char::to_uppercase);
            first.chain(letters).collect()
        })
        .collect();
    if words.is_empty() {
        title.to_owned()
    } else {
        words.join(" ")
    }
}

/// `promptTitle`.
pub fn prompt_title(prompt: &str) -> String {
    if prompt.chars().count() <= 80 {
        return prompt.to_owned();
    }
    format!("{}...", prompt.chars().take(77).collect::<String>())
}

/// `subagentCardDetail`: one line of plain text, without the note of a task that just ended.
pub fn card_detail(raw: &str) -> Option<String> {
    const ENDED: &str = "child task ended with status";
    if raw
        .get(..ENDED.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(ENDED))
    {
        return None;
    }
    let mut plain = String::new();
    for line in raw.lines() {
        let line = line.trim();
        let line = line.trim_start_matches('#').trim_start();
        let line = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .unwrap_or(line);
        plain.push_str(&strip_links(line).replace(['`', '*'], ""));
        plain.push(' ');
    }
    let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    (!plain.is_empty()).then_some(plain)
}

/// `[label](target)` becomes `label`.
fn strip_links(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let label = rest[open..].split_once("](");
        let target = label.and_then(|(label, after)| Some((label, after.find(')')?, after)));
        match target {
            Some((label, end, after)) if !label[1..].contains('[') => {
                out.push_str(&rest[..open]);
                out.push_str(&label[1..]);
                rest = &after[end + 1..];
            }
            _ => {
                out.push_str(&rest[..=open]);
                rest = &rest[open + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The result once settled, the progress until then.
fn said(agent: &Value) -> Option<String> {
    let filled = |value: &Value| {
        value
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
    };
    let (result, progress) = (filled(&agent["result"]), filled(&agent["progress"]));
    if is_terminal(text(agent, "status")) {
        result.or(progress)
    } else {
        progress.or(result)
    }
}

fn shortened(detail: String) -> String {
    if detail.chars().count() <= 280 {
        return detail;
    }
    let cut: String = detail.chars().take(279).collect();
    format!("{}\u{2026}", cut.trim_end())
}

/// `subagentDetailPreview`: on one line, its Markdown as written.
pub fn raw_preview(agent: Option<&Value>) -> Option<String> {
    let said = said(agent?)?;
    Some(shortened(
        said.split_whitespace().collect::<Vec<_>>().join(" "),
    ))
}

/// `formatCompactPreview` of the row: what the agent said, else its thread's last answer.
pub fn preview(agent: Option<&Value>, shell: Option<&ThreadShell>) -> Option<String> {
    let said = agent.and_then(said).or_else(|| {
        let message = shell?.extra.get("latestVisibleMessage")?;
        let text = message["text"].as_str()?;
        (message["role"] == "assistant" && !text.trim().is_empty()).then(|| text.to_owned())
    })?;
    Some(shortened(card_detail(&said)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agent(id: &str, child: Option<&str>, status: &str, minute: u32) -> Value {
        json!({
            "id": id,
            "runId": "run-1",
            "childThreadId": child,
            "status": status,
            "origin": "app_owned",
            "prompt": "Look around",
            "startedAt": format!("2026-01-01T00:{minute:02}:00.000Z"),
            "completedAt": null,
            "updatedAt": format!("2026-01-01T00:{minute:02}:30.000Z"),
        })
    }

    fn keys(agents: &[Value]) -> Vec<String> {
        let overview = overview(&"parent".into(), &[], agents, std::iter::empty());
        overview.rows.into_iter().map(|row| row.key).collect()
    }

    #[test]
    fn a_follow_up_replaces_its_subagent_and_live_work_comes_first() {
        let agents = [
            agent("a", Some("t1"), "completed", 1),
            agent("b", Some("t2"), "running", 2),
            agent("c", Some("t1"), "completed", 9),
            agent("d", None, "failed", 5),
        ];
        assert_eq!(keys(&agents), ["thread:t2", "thread:t1", "subagent:d"]);
        let statuses = ["completed", "running", "failed", "pending"];
        assert_eq!(
            summary(&statuses),
            "2 working \u{b7} 1 done \u{b7} 1 failed"
        );
    }

    #[test]
    fn workflow_steps_group_by_phase_and_end_with_their_workflow() {
        let mut coordinator = agent("w", None, "interrupted", 1);
        coordinator["workflow"] = json!({
            "name": "audit",
            "phases": [{"index": 0, "title": "Scan"}],
            "agents": [
                {"index": 1, "label": "two", "state": "running", "phaseIndex": 1, "startedAt": 5000},
                {"index": 0, "label": "one", "state": "completed", "phaseIndex": 0,
                 "startedAt": 1000, "durationMs": 61000, "result": "**All** [good](https://x.y)"},
            ],
        });
        let workflow = workflow(&coordinator).unwrap();
        let titles: Vec<_> = workflow
            .phases
            .iter()
            .map(|phase| phase.title.as_str())
            .collect();
        assert_eq!(titles, ["Scan", "Phase 2"]);
        assert_eq!(workflow.phases[1].members[0].status, "interrupted");
        let one = &workflow.phases[0].members[0];
        assert_eq!(one.timing.label(0).as_deref(), Some("1m"));
        assert_eq!(one.detail.as_deref(), Some("All good"));
    }

    #[test]
    fn titles_lose_their_prefix_and_path() {
        assert_eq!(display_title("Subagent: Look around"), "Look around");
        assert_eq!(display_title("/root/plan/fix_the_build"), "Fix The Build");
        assert_eq!(display_title("Plain"), "Plain");
    }
}
