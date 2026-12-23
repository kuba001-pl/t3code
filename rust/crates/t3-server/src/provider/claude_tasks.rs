//! Claude's `TaskCreate`, `TaskUpdate` and `TaskList` tools as one todo list. Subagents share the
//! session's store, so their calls change the parent turn's list too.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const LIST_ID: &str = "CLAUDE_CODE_TASK_LIST_ID";

#[derive(Clone, Debug, PartialEq)]
struct Task {
    id: String,
    text: String,
    status: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskList(Vec<Task>);

/// A native thread's list (`taskListsByNativeThread`): unset until a task tool ran, `None`
/// inside once Claude's store turned out unreadable.
pub type SharedList = Arc<Mutex<Option<Option<TaskList>>>>;

#[derive(Clone, Default)]
pub struct Tasks {
    pub list: SharedList,
    /// Where Claude keeps this thread's list.
    pub directory: PathBuf,
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn status(value: &Value) -> Option<&'static str> {
    match value.as_str()? {
        "pending" => Some("pending"),
        "in_progress" => Some("running"),
        "completed" => Some("completed"),
        _ => None,
    }
}

/// A subagent's result carries only the text "Task #3 created successfully: <subject>".
fn created_from_text(result: &str) -> Option<(String, String)> {
    let (id, subject) = result
        .strip_prefix("Task #")?
        .split_once(" created successfully: ")?;
    (!id.is_empty() && !id.contains(char::is_whitespace) && !subject.is_empty())
        .then(|| (id.to_owned(), subject.trim().to_owned()))
}

impl TaskList {
    fn set(&mut self, task: Task) {
        match self.0.iter_mut().find(|known| known.id == task.id) {
            Some(known) => *known = task,
            None => self.0.push(task),
        }
    }

    pub fn steps(&self) -> Vec<Value> {
        self.0
            .iter()
            .map(|task| {
                json!({"id": format!("task-{}", task.id), "text": task.text,
                    "status": task.status})
            })
            .collect()
    }

    /// `applyClaudeTaskTool`: the list after the call, or `None` when it changed nothing.
    fn apply(&self, tool: &str, input: &Value, result: &Value) -> Option<Self> {
        let mut next = self.clone();
        match tool {
            "TaskList" => {
                let mut listed = Self::default();
                for task in result["tasks"].as_array()? {
                    if let (Some(id), Some(text), Some(status)) = (
                        text(&task["id"]),
                        text(&task["subject"]),
                        status(&task["status"]),
                    ) {
                        listed.set(Task { id, text, status });
                    }
                }
                (!listed.0.is_empty() || !self.0.is_empty()).then_some(listed)
            }
            "TaskCreate" => {
                let (told_id, told_subject) = result.as_str().and_then(created_from_text).unzip();
                next.set(Task {
                    id: text(&result["task"]["id"]).or(told_id)?,
                    text: text(&result["task"]["subject"])
                        .or(told_subject)
                        .or_else(|| text(&input["subject"]))?,
                    status: "pending",
                });
                Some(next)
            }
            "TaskUpdate" => {
                if result["success"] == false
                    || result
                        .as_str()
                        .is_some_and(|text| !text.starts_with("Updated task #"))
                {
                    return None;
                }
                let id = text(&input["taskId"]).or_else(|| text(&result["taskId"]))?;
                let at = next.0.iter().position(|task| task.id == id)?;
                if input["status"] == "deleted" {
                    next.0.remove(at);
                    return Some(next);
                }
                let task = &mut next.0[at];
                if let Some(subject) = text(&input["subject"]) {
                    task.text = subject;
                }
                if let Some(status) = status(&input["status"]) {
                    task.status = status;
                }
                (next != *self).then_some(next)
            }
            _ => None,
        }
    }
}

impl Tasks {
    /// The todo steps a settled task tool leaves, or `None` when it changed nothing.
    pub fn settle(&self, tool: &str, input: &Value, result: Option<&Value>) -> Option<Vec<Value>> {
        if !matches!(tool, "TaskCreate" | "TaskUpdate" | "TaskList") {
            return None;
        }
        let result = result.unwrap_or(&Value::Null);
        let mut slot = super::lock(&self.list);
        // A structured TaskList is a snapshot; anything else needs Claude's persisted list once.
        let stored = (slot.is_none() && !(tool == "TaskList" && result["tasks"].is_array()))
            .then(|| read(&self.directory))
            .flatten();
        let known = slot.clone().flatten();
        let next = known
            .as_ref()
            .or(stored.as_ref())
            .unwrap_or(&TaskList::default())
            .apply(tool, input, result)
            .or(stored);
        *slot = Some(next.clone().or(known));
        next.map(|list| list.steps())
    }
}

fn env_value(env: &[(String, String)], name: &str) -> Option<String> {
    env.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var(name).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// `claudeTaskListId`: Claude keys lists by session, so /clear would start an empty one.
pub fn list_id(env: &[(String, String)], thread_id: &str) -> String {
    env_value(env, LIST_ID).unwrap_or_else(|| thread_id.to_owned())
}

/// `claudeTaskListDirectory`.
pub fn directory(env: &[(String, String)], cwd: &str, list_id: &str) -> PathBuf {
    let config = super::claude_fork::config_dir(env).unwrap_or_default();
    let name: String = list_id
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') => c,
            _ => '-',
        })
        .collect();
    Path::new(cwd).join(config).join("tasks").join(name)
}

/// `readClaudeTaskList`: the numbered task files, in number order.
fn read(directory: &Path) -> Option<TaskList> {
    let mut files: Vec<(u64, PathBuf)> = std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let number = name.to_str()?.strip_suffix(".json")?;
            if !number.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((number.parse().ok()?, entry.path()))
        })
        .collect();
    files.sort();
    let mut list = TaskList::default();
    for (_, path) in files {
        let Some(task) = std::fs::read_to_string(path)
            .ok()
            .and_then(|contents| serde_json::from_str::<Value>(&contents).ok())
        else {
            continue;
        };
        let internal = match &task["metadata"]["_internal"] {
            Value::Null | Value::Bool(false) => false,
            Value::String(text) => !text.is_empty(),
            Value::Number(number) => number.as_f64() != Some(0.0),
            _ => true,
        };
        if internal || !(task["metadata"].is_object() || task.get("metadata").is_none()) {
            continue;
        }
        if let (Some(id), Some(text), Some(status)) = (
            text(&task["id"]),
            text(&task["subject"]),
            status(&task["status"]),
        ) {
            list.set(Task { id, text, status });
        }
    }
    Some(list)
}

/// `adoptClaudeSessionTaskList`: sessions started before T3 named the list keep their tasks
/// under the session id.
pub fn adopt_session_list(env: &[(String, String)], cwd: &str, thread_id: &str, session_id: &str) {
    if env_value(env, LIST_ID).is_some() {
        return;
    }
    let target = directory(env, cwd, thread_id);
    let source = directory(env, cwd, session_id);
    if target.exists() || !source.exists() {
        return;
    }
    if let Err(error) = copy_dir(&source, &target) {
        eprintln!("claude: could not adopt the session's task list: {error}");
    }
}

fn copy_dir(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let to = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), &to)?;
        }
    }
    Ok(())
}
