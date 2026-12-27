//! What Antigravity's own records say about work ACP does not report (`AntigravityChildWork.ts`):
//! queued replies, children that outlive their call, a swarm's progress and the model that ran.
//! A record that is missing, linked or unreadable proves nothing.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::orchestration::native_child_work::launches::{self, UNNAMED_BATCH};
use crate::orchestration::native_child_work::records::{self, Child, Message};
use crate::orchestration::native_child_work::transcript::{self, TRANSCRIPT_CAP, Tail};
use crate::time::parse_iso;

const MAX_CHILDREN: usize = 1_024;
const MAX_INBOX_FILES: usize = 16_384;
const MAX_MESSAGE_FILES: usize = 8_192;
const HIGH: &str = "MESSAGE_PRIORITY_HIGH";
const LOW: &str = "MESSAGE_PRIORITY_LOW";
const KILLED: &str = "SUBAGENT_STATE_KILLED";
/// agy writes one of these to the parent when a server restart or the user's Stop ends every
/// subagent and background task. It leaves the stopped children's records ALIVE.
const STOP_REASONS: [&str; 2] = [
    "stopped due to server restart",
    "stopped due to user force cancellation",
];

/// One line of `transcript.jsonl`.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Step {
    pub index: i64,
    pub kind: String,
    pub status: Option<String>,
    pub at: Option<i64>,
    pub thinking: Option<String>,
    pub content: Option<String>,
    pub error: Option<String>,
    pub model: Option<String>,
    /// Each call's name and arguments.
    pub calls: Vec<(String, Value)>,
}

impl Step {
    pub(super) fn parse(line: &str) -> Option<Self> {
        let line: Value = serde_json::from_str(line).ok()?;
        let line = line.as_object()?;
        let text = |key: &str| match line.get(key) {
            None => Some(None),
            Some(Value::String(text)) => Some(Some(text.clone())),
            Some(_) => None,
        };
        let index = line.get("step_index")?.as_f64()?;
        if index < 0.0 || index.fract() != 0.0 {
            return None;
        }
        text("source")?;
        let calls = match line.get("tool_calls") {
            None => Vec::new(),
            Some(calls) => calls
                .as_array()?
                .iter()
                .map(|call| {
                    let input = transcript::arguments(call.get("args"));
                    Some((call.get("name")?.as_str()?.to_owned(), input))
                })
                .collect::<Option<_>>()?,
        };
        Some(Self {
            index: index as i64,
            kind: text("type")??,
            status: text("status")?,
            at: text("created_at")?.as_deref().and_then(parse_iso),
            thinking: text("thinking")?,
            content: text("content")?,
            error: text("error")?,
            model: text("model")?,
            calls,
        })
    }

    pub(super) fn all(contents: &str) -> Vec<Self> {
        contents.split('\n').filter_map(Self::parse).collect()
    }

    pub(super) fn state(&self) -> String {
        self.status
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_uppercase()
    }

    pub(super) fn is_running(&self) -> bool {
        matches!(self.state().as_str(), "RUNNING" | "PENDING" | "IN_PROGRESS")
    }

    /// Whether the step is a call's result rather than a step of the conversation.
    pub(super) fn is_result(&self) -> bool {
        !matches!(
            self.kind.as_str(),
            "PLANNER_RESPONSE" | "SYSTEM_MESSAGE" | "USER_INPUT" | "CHECKPOINT" | "ERROR_MESSAGE"
        )
    }

    fn planner_model(&self) -> Option<String> {
        let model = self
            .model
            .as_deref()
            .filter(|_| self.kind == "PLANNER_RESPONSE")?;
        Some(model.trim().to_owned()).filter(|model| !model.is_empty())
    }
}

/// agy names the model a session ran only on its planner steps.
pub(super) fn latest_model(steps: &[Step]) -> Option<String> {
    steps.iter().rev().find_map(Step::planner_model)
}

fn root(profile: &Path, session: &str) -> Option<PathBuf> {
    records::is_native_id(session)
        .then(|| std::fs::canonicalize(profile).ok())
        .flatten()
}

fn tail(profile: &Path, session: &str) -> Option<Tail> {
    let child = Child {
        conversation_id: session.to_owned(),
        log_uri: None,
    };
    transcript::tail(profile, &child, TRANSCRIPT_CAP)
}

fn last_step(profile: &Path, session: &str) -> Option<Step> {
    let tail = tail(profile, session)?;
    Step::parse(
        tail.contents
            .trim_end_matches(['\n', '\r'])
            .rsplit('\n')
            .next()?,
    )
}

/// `readAntigravityExecutedModel`: the model of the latest reply since the last user prompt.
pub(crate) fn executed_model(profile: &Path, session: &str) -> Option<String> {
    let profile = root(profile, session)?;
    let steps = Step::all(&tail(&profile, session)?.contents);
    steps
        .iter()
        .rev()
        .take_while(|step| step.kind != "USER_INPUT")
        .find_map(Step::planner_model)
}

/// `readUnreadWakingInboxMessage`: whether a high-priority message waits unread; `None` when the
/// inbox cannot be read in full.
fn unread_wake(profile: &Path, session: &str) -> Option<bool> {
    let folder = [
        "antigravity-acp",
        "brain",
        session,
        ".system_generated",
        "messages",
    ];
    let Some(inbox) = records::managed_path(profile, &folder, false) else {
        return Some(false);
    };
    let mut names: Vec<String> = std::fs::read_dir(&inbox)
        .ok()?
        .map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect::<Option<_>>()?;
    let has_receipts = names.iter().any(|name| name == "read.json");
    names.retain(|name| name.ends_with(".json") && name != "read.json");
    if names.is_empty() {
        return Some(false);
    }
    if names.len() > MAX_INBOX_FILES {
        return None;
    }
    let receipts = if has_receipts {
        let receipts = records::json_file(&inbox.join("read.json"))?;
        receipts
            .as_object()?
            .values()
            .all(Value::is_boolean)
            .then_some(receipts)?
    } else {
        Value::Null
    };
    names.retain(|name| receipts[name.trim_end_matches(".json")] != true);
    if names.len() > MAX_MESSAGE_FILES {
        return None;
    }
    let mut unreadable = false;
    for name in names {
        let Some(message) = records::json_file(&inbox.join(name)).filter(Value::is_object) else {
            unreadable = true;
            continue;
        };
        if message["id"]
            .as_str()
            .is_some_and(|id| receipts[id] == true)
        {
            continue;
        }
        if message["priority"] == HIGH {
            return Some(true);
        }
    }
    (!unreadable).then_some(false)
}

/// `readAntigravityPendingReply`: a wake is queued, or was taken up without an answer yet.
pub(crate) fn pending_reply(profile: &Path, session: &str) -> bool {
    let Some(profile) = root(profile, session) else {
        return false;
    };
    if unread_wake(&profile, session) == Some(true) {
        return true;
    }
    last_step(&profile, session)
        .filter(|step| step.kind == "SYSTEM_MESSAGE")
        .is_some_and(|step| {
            step.content.is_none_or(|content| {
                content.contains(&format!("priority={HIGH}"))
                    || !content.contains(&format!("priority={LOW}"))
            })
        })
}

/// The latest report per child in the parent's inbox (an undated one counts as the latest), and
/// when agy last told the parent that it stopped all of its subagents.
struct ParentInbox {
    reported: HashMap<String, i64>,
    stopped_at: Option<i64>,
}

fn parent_inbox(profile: &Path, session: &str) -> Option<ParentInbox> {
    let mut parent = ParentInbox {
        reported: HashMap::new(),
        stopped_at: None,
    };
    for message in records::inbox(profile, session)? {
        let system = message.sender == "system";
        // A child that ends its turn without a message is reported by a notice of the runtime,
        // which names it only in its metadata.
        let child = if system {
            message.about.clone()
        } else {
            Some(message.sender.clone())
        };
        if let Some(child) = child {
            let at = message.at.unwrap_or(i64::MAX);
            let latest = parent.reported.entry(child).or_insert(at);
            *latest = at.max(*latest);
        }
        // A child's idle report quotes its last response, so only a notice that names no child
        // counts.
        let content = message.content.as_deref().unwrap_or_default();
        if system
            && message.about.is_none()
            && content.starts_with("[Notice]")
            && STOP_REASONS.iter().any(|reason| content.contains(reason))
        {
            parent.stopped_at = parent.stopped_at.max(message.at);
        }
    }
    Some(parent)
}

/// A reported child is at work again once the parent writes to it after its report.
fn instructed_since(parent: &ParentInbox, child: &str, inbox: &[Message], root: &str) -> bool {
    parent.reported.get(child).is_none_or(|reported| {
        inbox
            .iter()
            .any(|message| message.sender == root && message.at.is_some_and(|at| at > *reported))
    })
}

/// `stoppedByNotice`: the child's newest step predates the stop and nothing woke it since. Steps
/// have whole seconds, so one in the notice's second leaves the child at work.
fn stopped_by_notice(
    profile: &Path,
    child: &str,
    inbox: &[Message],
    stopped_at: Option<i64>,
) -> bool {
    let Some(second) = stopped_at.map(|at| at.div_euclid(1000) * 1000) else {
        return false;
    };
    // A low-priority notice (its killed task's report) arrives after the stop without waking it.
    let woken = inbox.iter().any(|message| {
        message.priority.as_deref() != Some(LOW) && message.at.is_none_or(|at| at >= second)
    });
    let Some(last) = last_step(profile, child).filter(|_| !woken) else {
        return false;
    };
    if last.at.is_none_or(|at| at >= second) || unread_wake(profile, child) != Some(false) {
        return false;
    }
    // A wake taken up between the two reads leaves no unread message but adds a step.
    last_step(profile, child).is_some_and(|step| {
        (step.index, step.kind, step.status) == (last.index, last.kind, last.status)
    })
}

struct Member {
    killed: bool,
    parked: bool,
    stopped: bool,
    working: bool,
}

/// `readDiskSwarmMembersByConversationId`.
fn swarm(profile: &Path, session: &str) -> BTreeMap<String, Member> {
    let path = [
        "antigravity-acp",
        "brain",
        session,
        ".system_generated",
        "swarm",
        "members.json",
    ];
    let roster = records::managed_path(profile, &path, true)
        .and_then(|path| records::json_file(&path))
        .unwrap_or_default();
    let mut members = BTreeMap::new();
    for member in roster["members"]
        .as_object()
        .into_iter()
        .flat_map(|all| all.values())
    {
        let field = |key: &str| member[key].as_str();
        let Some(id) = field("conversation_id")
            .filter(|id| *id != session && records::is_native_id(id))
            .filter(|_| field("role") != Some("coordinator"))
        else {
            continue;
        };
        let (desired, phase, wake) = (field("desired_state"), field("phase"), field("wake_mode"));
        let is = |state: &str| desired == Some(state) || phase == Some(state);
        let killed = member["killed"] == true || is("KILLED");
        members.insert(
            id.to_owned(),
            Member {
                killed,
                parked: matches!(wake, Some("mentions" | "anything")),
                stopped: is("STOPPED"),
                working: !killed
                    && wake == Some("working")
                    && desired.is_none_or(|state| state == "RUNNING")
                    && phase.is_none_or(|state| state == "RUNNING"),
            },
        );
    }
    members
}

fn is_killed(profile: &Path, session: &str, child: &str) -> bool {
    records::descriptor(profile, session, child).is_some_and(|record| record["state"] == KILLED)
}

/// `readAntigravityChildrenAtWork`: the calls whose children go on after them. A child is done, or
/// waits for guidance, once its message or idle notice is in the parent's inbox or its record says
/// it was killed. `tasks` pairs each call with the child session it named.
pub(crate) fn children_at_work(
    profile: &Path,
    session: &str,
    tasks: &[(String, Option<String>)],
) -> HashSet<String> {
    let mut at_work = HashSet::new();
    let Some(profile) = root(profile, session).filter(|_| !tasks.is_empty()) else {
        return at_work;
    };
    let detached = records::detached_ids(&profile, session).unwrap_or_default();
    let members = swarm(&profile, session);
    let live = |member: &Member| !(member.killed || member.parked || member.stopped);
    let mut children: Vec<String> = members
        .iter()
        .filter(|(_, member)| live(member))
        .map(|(id, _)| id.clone())
        .take(MAX_CHILDREN)
        .collect();
    children.extend(detached.into_iter().filter(|id| !members.contains_key(id)));
    let mut parent = None;
    let known = |id: &str| tasks.iter().any(|(task, _)| task == id);
    for child in children {
        // A kill only marks the record; a killed child never reports.
        if is_killed(&profile, session, &child) {
            continue;
        }
        let is_member = members.contains_key(&child);
        let mut inbox = None;
        // Swarm workers report board notices to the coordinator while they work, so the live
        // roster decides over old inbox entries.
        if !is_member {
            let parent = parent.get_or_insert_with(|| parent_inbox(&profile, session));
            let Some(parent) = parent else {
                continue;
            };
            let reported = parent.reported.contains_key(&child);
            if reported || parent.stopped_at.is_some() {
                inbox = records::inbox(&profile, &child);
            }
            match &inbox {
                None if reported => continue,
                Some(inbox)
                    if !instructed_since(parent, &child, inbox, session)
                        || stopped_by_notice(&profile, &child, inbox, parent.stopped_at) =>
                {
                    continue;
                }
                _ => {}
            }
        }
        let direct = format!("swarm:{child}");
        let mut matched = false;
        for (task, named) in tasks {
            if *task == direct || named.as_deref() == Some(child.as_str()) {
                at_work.insert(task.clone());
                matched = true;
            }
        }
        if is_member && matched {
            continue;
        }
        for message in inbox
            .or_else(|| records::inbox(&profile, &child))
            .unwrap_or_default()
        {
            if let Some(id) =
                records::launch_call(&message, session).and_then(|call| call["id"].as_str())
                && known(id)
            {
                at_work.insert(id.to_owned());
            }
        }
    }
    at_work
}

/// A child at work that an earlier run launched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Detached {
    pub task_id: String,
    pub child_session_id: String,
    pub title: String,
    pub prompt: String,
}

/// `readAntigravityDetachedChildrenAtWork`: children outlive T3's process and the run that
/// launched them, so a later run takes them on from these records.
pub(crate) fn detached_children(profile: &Path, session: &str) -> Vec<Detached> {
    let Some(profile) = root(profile, session) else {
        return Vec::new();
    };
    let mut parent = None;
    let mut found = Vec::new();
    for child in records::detached_ids(&profile, session).unwrap_or_default() {
        let Some(record) = records::descriptor(&profile, session, &child)
            .filter(|record| record["state"] != KILLED)
        else {
            continue;
        };
        let parent = parent.get_or_insert_with(|| parent_inbox(&profile, session));
        let Some(parent) = parent else {
            return Vec::new();
        };
        let Some(inbox) = records::inbox(&profile, &child) else {
            continue;
        };
        if !instructed_since(parent, &child, &inbox, session)
            || stopped_by_notice(&profile, &child, &inbox, parent.stopped_at)
        {
            continue;
        }
        let launched = inbox.iter().find_map(|message| {
            let call = records::launch_call(message, session)?;
            (call["name"] == "invoke_subagent").then_some((message, call))
        });
        let Some((message, call)) = launched else {
            continue;
        };
        let asked = call["argumentsJson"]
            .as_str()
            .and_then(|text| serde_json::from_str(text).ok())
            .and_then(|input| launches::of_tool_input(&input))
            .unwrap_or_else(|| {
                let role = record["subagentDescriptor"]["role"].as_str();
                vec![launches::Launch {
                    role: role.unwrap_or(UNNAMED_BATCH).to_owned(),
                    prompt: message.content.clone().unwrap_or_default(),
                }]
            });
        let batch = launches::describe(&asked);
        found.push(Detached {
            task_id: call["id"].as_str().unwrap_or_default().to_owned(),
            child_session_id: child,
            title: batch.title.unwrap_or_default(),
            prompt: batch.prompt,
        });
    }
    found
}

/// `AcpPromptBackgroundActivity`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Activity {
    /// Work runs now, so the prompt's deadline waits even without news.
    pub holds: bool,
    /// One token per worker, which changes when it advances.
    pub tokens: HashSet<String>,
}

macro_rules! regex {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect("regex"));
    };
}
regex!(
    TASK_STARTED,
    r"(?m)^Tool is running as a background task with task id: (\S+)$"
);
regex!(TASK_FINISHED, r#"^Task id "([^"]+)" finished with result:"#);
regex!(
    TASK_CANCELLED,
    r#"^(?:Created At: .*\nCompleted At: .*\n)*Task "([^"]+)" cancelled\.\s*$"#
);

/// The task a finish notice is from. Its header is the first `[Message] ` line, and the task sends
/// it itself, so the sender is the task's id. The result after it can quote anything.
fn finished_task(content: &str) -> Option<&str> {
    let header = content
        .lines()
        .find(|line| line.starts_with("[Message] "))?;
    let (fields, message) = header.split_once(" content=")?;
    let sender = fields
        .split(' ')
        .find_map(|field| field.strip_prefix("sender="))?;
    let task = TASK_FINISHED.captures(message)?.get(1)?.as_str();
    (task == sender).then_some(task)
}

/// agy returns a backgrounded command as a running step that names a task and never rewrites it;
/// its end comes as a finish notice or a cancel. A task from an earlier agent process died with it.
fn has_live_task(steps: &[Step], started_at: i64) -> bool {
    let mut live = HashSet::new();
    let mut calls: &[(String, Value)] = &[];
    let mut result = 0;
    for step in steps {
        if step.kind == "CHECKPOINT" {
            continue;
        }
        let content = step.content.as_deref();
        if !step.is_result() {
            calls = &step.calls;
            result = 0;
            if step.kind == "SYSTEM_MESSAGE"
                && let Some(task) = content.and_then(finished_task)
            {
                live.remove(task);
            }
            continue;
        }
        let call = calls.get(result).map(|(name, _)| name.as_str());
        result += 1;
        let Some(content) = content else {
            continue;
        };
        let named = |pattern: &Regex| {
            let task = pattern.captures(content)?.get(1)?.as_str();
            Some(task.to_owned())
        };
        if call == Some("manage_task") {
            if let Some(task) = named(&TASK_CANCELLED) {
                live.remove(&*task);
            }
        } else if step.is_running() && step.at.is_some_and(|at| at >= started_at) {
            live.extend(named(&TASK_STARTED));
        }
    }
    !live.is_empty()
}

#[derive(Default)]
struct Progress {
    bytes: u64,
    last: i64,
    open_call: bool,
    /// A command the worker started runs, also while the worker is parked.
    command: bool,
    /// A running command with no time, which counts as progress but holds nothing.
    untimed_command: bool,
}

fn worker_progress(profile: &Path, worker: &str, started_at: i64) -> Progress {
    // A missing transcript gives a constant token, which never extends the deadline.
    let Some(tail) = tail(profile, worker) else {
        return Progress {
            last: -1,
            ..Default::default()
        };
    };
    let steps = Step::all(&tail.contents);
    let mut results = Vec::new();
    let mut planner = None;
    for step in steps.iter().rev().filter(|step| step.kind != "CHECKPOINT") {
        if !step.is_result() {
            planner = Some(step).filter(|step| step.kind == "PLANNER_RESPONSE");
            break;
        }
        results.insert(0, step);
    }
    // Results pair one to one with the planner's calls. A call planned before the current agent
    // process started died with it.
    let calls = planner.map_or(&[][..], |planner| planner.calls.as_slice());
    let current = planner.is_some_and(|step| step.at.is_some_and(|at| at >= started_at));
    let result = |index: usize| results.get(index).copied();
    let open_call = calls.iter().enumerate().any(|(index, (name, _))| {
        name != "swarm_wait" && result(index).is_none_or(Step::is_running)
    });
    let command = calls.iter().enumerate().any(|(index, (name, _))| {
        name == "run_command" && result(index).is_some_and(Step::is_running)
    });
    Progress {
        bytes: tail.size,
        last: steps.last().map_or(-1, |step| step.index),
        open_call: current && open_call,
        command: (current && command) || has_live_task(&steps, started_at),
        untimed_command: command && planner.is_some_and(|step| step.at.is_none()),
    }
}

/// `readAntigravityPromptBackgroundActivity`: native swarm work the silence deadline cannot see.
pub(crate) fn background_activity(
    profile: &Path,
    session: &str,
    started_at: i64,
) -> Option<Activity> {
    let profile = root(profile, session)?;
    let members = swarm(&profile, session);
    let workers: Vec<&String> = members
        .iter()
        .filter(|(_, member)| !member.killed && !member.stopped)
        .map(|(id, _)| id)
        .collect();
    if workers.is_empty() || workers.len() > MAX_CHILDREN {
        return None;
    }
    let read: Vec<(&String, Progress)> = workers
        .into_iter()
        .filter(|worker| !is_killed(&profile, session, worker))
        .map(|worker| (worker, worker_progress(&profile, worker, started_at)))
        .collect();
    // A worker woken during the reads counts; one parked in both stays inert.
    let latest = swarm(&profile, session);
    let mut activity = None;
    for (worker, progress) in read {
        let works = |members: &BTreeMap<String, Member>| {
            members.get(worker).is_some_and(|member| member.working)
        };
        let working = works(&members) || works(&latest);
        let tracked = working || progress.untimed_command;
        if !tracked && !progress.command {
            continue;
        }
        let activity: &mut Activity = activity.get_or_insert_default();
        activity.holds |= progress.command || (working && progress.open_call);
        if tracked {
            activity
                .tokens
                .insert(format!("{worker}:{}:{}", progress.bytes, progress.last));
        }
    }
    activity
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ROOT: &str = "root-1";
    const CHILD: &str = "child-1";

    struct Profile(tempfile::TempDir);

    impl Profile {
        fn new() -> Self {
            Self(tempfile::tempdir().expect("dir"))
        }

        fn write(&self, session: &str, path: &str, contents: &str) {
            let file = self
                .0
                .path()
                .join("antigravity-acp/brain")
                .join(session)
                .join(".system_generated")
                .join(path);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("folder");
            std::fs::write(file, contents).expect("file");
        }

        fn message(&self, to: &str, name: &str, message: &Value) {
            self.write(to, &format!("messages/{name}.json"), &message.to_string());
        }
    }

    #[test]
    fn a_child_is_at_work_until_it_reports_and_again_once_it_is_told_more() {
        let profile = Profile::new();
        let tasks = [("call-1".to_owned(), None)];
        let at_work = || !children_at_work(profile.0.path(), ROOT, &tasks).is_empty();
        assert!(!at_work());
        profile.write(
            ROOT,
            &format!("subagents/{CHILD}.json"),
            "{\"state\":\"ALIVE\"}",
        );
        let launch = json!({"sender": ROOT, "timestamp": "2026-12-24T10:00:00Z", "content": "Count",
            "sourceMetadata": {"tool": {"toolCall": {"id": "call-1", "name": "invoke_subagent",
                "argumentsJson": "{\"Role\":\"Counter\",\"Prompt\":\"Count the files\"}"}}}});
        profile.message(CHILD, "a", &launch);
        assert!(at_work());
        assert_eq!(
            detached_children(profile.0.path(), ROOT),
            [Detached {
                task_id: "call-1".into(),
                child_session_id: CHILD.into(),
                title: "Counter".into(),
                prompt: "Count the files".into(),
            }]
        );
        let report =
            json!({"sender": CHILD, "timestamp": "2026-12-24T10:01:00Z", "priority": HIGH});
        profile.message(ROOT, "r", &report);
        assert!(!at_work());
        assert!(pending_reply(profile.0.path(), ROOT));
        profile.write(ROOT, "messages/read.json", "{\"r\":true}");
        assert!(!pending_reply(profile.0.path(), ROOT));
        let more =
            json!({"sender": ROOT, "timestamp": "2026-12-24T10:02:00Z", "content": "And folders"});
        profile.message(CHILD, "b", &more);
        assert!(at_work());
    }
}
