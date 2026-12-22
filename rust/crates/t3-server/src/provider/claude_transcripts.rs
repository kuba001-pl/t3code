//! What Claude Code records only in a subagent's own transcript
//! (`<config>/projects/<project>/<session>/subagents/agent-<task>.jsonl`): the `Agent` call that
//! launched it, the effort it runs at and, for replies never streamed, its model.

use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedSender, WeakUnboundedSender};

/// The frame [`follow_effort`] adds to the CLI's stream once a running subagent's effort is known.
pub(crate) const EFFORT_FRAME: &str = "t3_subagent_effort";
/// `WORKFLOW_MEMBER_TRANSCRIPT_FLUSH_MS`.
pub(crate) const FLUSH: Duration = Duration::from_millis(500);
/// `CLAUDE_SUBAGENT_TRANSCRIPT_POLL`.
const POLL: Duration = Duration::from_secs(1);
/// `CLAUDE_SUBAGENT_TRANSCRIPT_LOCATE_ATTEMPTS`.
const LOCATE_ATTEMPTS: usize = 10;

/// Where one native session keeps its subagents' transcripts.
#[derive(Clone)]
pub(crate) struct Transcripts {
    pub config_dir: PathBuf,
    pub session_id: String,
}

/// The first reply a transcript holds so far (`WorkflowAgentMetadata`).
#[derive(Default)]
struct FirstReply {
    offset: u64,
    message_id: Option<String>,
    effort: Option<String>,
}

fn named(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

impl Transcripts {
    fn subagent_dirs(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.config_dir.join("projects"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|project| project.path().join(&self.session_id).join("subagents"))
            .filter(|dir| dir.is_dir())
            .collect()
    }

    /// `findSubagentTranscriptDir`.
    fn locate(&self, task_id: &str) -> Option<PathBuf> {
        let plain = !task_id.is_empty()
            && task_id.len() <= 128
            && task_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !plain {
            return None;
        }
        let name = format!("agent-{task_id}.jsonl");
        self.subagent_dirs()
            .into_iter()
            .map(|dir| dir.join(&name))
            .find(|path| path.is_file())
    }

    /// `subagentLaunchToolUseId`: the `Agent` call that launched a subagent.
    pub fn launch_tool_use(&self, task_id: &str) -> Option<String> {
        fn find(dir: &Path, name: &str) -> Option<PathBuf> {
            let direct = dir.join(name);
            if direct.is_file() {
                return Some(direct);
            }
            std::fs::read_dir(dir)
                .ok()?
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .find_map(|entry| find(&entry.path(), name))
        }
        let name = format!("agent-{task_id}.jsonl");
        let path = self
            .subagent_dirs()
            .iter()
            .find_map(|dir| find(dir, &name))?;
        let meta = std::fs::read_to_string(path.with_extension("meta.json")).ok()?;
        let meta: Value = serde_json::from_str(&meta).ok()?;
        meta["toolUseId"].as_str().map(str::to_owned)
    }

    /// `subagentModel`: the model of the last reply.
    pub fn model(&self, task_id: &str) -> Option<String> {
        let text = std::fs::read_to_string(self.locate(task_id)?).ok()?;
        text.lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["type"] == "assistant")
            .find_map(|entry| named(&entry["message"]["model"]).map(str::to_owned))
            .filter(|model| model != "<synthetic>")
    }

    /// The effort a settled subagent ran at.
    pub fn effort(&self, task_id: &str) -> Option<String> {
        self.locate(task_id)?;
        let mut reply = FirstReply::default();
        self.read_on(task_id, &mut reply);
        reply.effort
    }

    /// The transcript is there but its first reply is not written yet.
    pub fn unflushed(&self, task_id: &str) -> bool {
        if self.locate(task_id).is_none() {
            return false;
        }
        let mut reply = FirstReply::default();
        self.read_on(task_id, &mut reply) && reply.message_id.is_none()
    }

    /// `readSubagentTranscriptMetadata`: reads the complete lines written since the last read;
    /// false when the transcript cannot be read.
    fn read_on(&self, task_id: &str, reply: &mut FirstReply) -> bool {
        let Some(path) = self.locate(task_id) else {
            return false;
        };
        let mut written = Vec::new();
        let read = std::fs::File::open(&path).and_then(|mut file| {
            file.seek(SeekFrom::Start(reply.offset))?;
            file.read_to_end(&mut written)
        });
        if read.is_err() {
            return false;
        }
        let complete = written
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        reply.offset += complete as u64;
        for line in written[..complete].split(|byte| *byte == b'\n') {
            let Ok(entry) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            if entry["type"] != "assistant"
                || entry["isMeta"] == true
                || entry["isApiErrorMessage"] == true
                || named(&entry["uuid"]).is_none()
            {
                continue;
            }
            let id = named(&entry["message"]["id"]).map(str::to_owned);
            if id.is_none() || id != reply.message_id {
                reply.effort = None;
            }
            reply.message_id = id;
            if let Some(effort) = named(&entry["effort"]) {
                reply.effort = Some(effort.to_owned());
            }
        }
        true
    }
}

#[derive(Default)]
struct RunningState {
    /// The run each running subagent belongs to, by task.
    runs: HashMap<String, String>,
    followed: HashSet<String>,
}

/// The subagents running now.
#[derive(Clone, Default)]
pub(crate) struct Running(Arc<Mutex<RunningState>>);

impl Running {
    pub fn set(&self, task_id: &str, run_id: Option<&str>) {
        let mut state = super::lock(&self.0);
        match run_id {
            Some(run_id) => state.runs.insert(task_id.to_owned(), run_id.to_owned()),
            None => state.runs.remove(task_id),
        };
    }

    fn runs_in(&self, task_id: &str, run_id: &str) -> bool {
        super::lock(&self.0)
            .runs
            .get(task_id)
            .is_some_and(|run| run == run_id)
    }
}

/// `followSubagentTranscriptEffort`: Claude Code writes a subagent's effort with its first reply.
/// When the launch named none, the transcript is followed to that reply, so a running subagent
/// shows its effort before it settles.
pub(crate) fn follow_effort(
    transcripts: Transcripts,
    running: Running,
    frames: WeakUnboundedSender<Value>,
    task_id: String,
    run_id: String,
) {
    if !super::lock(&running.0).followed.insert(task_id.clone()) {
        return;
    }
    tokio::spawn(async move {
        let mut reply = FirstReply::default();
        let mut located = false;
        for attempt in 0.. {
            if attempt > 0 {
                tokio::time::sleep(POLL).await;
            }
            // A settle reads the transcript itself.
            if !running.runs_in(&task_id, &run_id) || frames.upgrade().is_none() {
                break;
            }
            located = located || transcripts.locate(&task_id).is_some();
            if !located {
                if attempt + 1 >= LOCATE_ATTEMPTS {
                    break;
                }
                continue;
            }
            if !transcripts.read_on(&task_id, &mut reply) {
                break;
            }
            if reply.message_id.is_some() {
                if let Some(effort) = &reply.effort
                    && let Some(frames) = frames.upgrade()
                {
                    let _ = UnboundedSender::send(
                        &frames,
                        json!({"type": EFFORT_FRAME, "task_id": task_id, "run_id": run_id,
                            "effort": effort}),
                    );
                }
                break;
            }
        }
        super::lock(&running.0).followed.remove(&task_id);
    });
}
