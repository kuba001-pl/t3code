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
/// The frame [`poll`] adds while a task's transcript is shown as it is written.
pub(crate) const TRANSCRIPT_FRAME: &str = "t3_subagent_transcript";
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

/// `TRANSCRIPT_READ_BYTE_CAP`.
const READ_CAP: u64 = 512 * 1024;

/// `WorkflowAgentTranscriptCursor`: how far a transcript was read, and which file that was.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Cursor {
    offset: u64,
    file: Option<(u64, u64)>,
}

/// `WorkflowAgentMetadata`: what the last reply says about itself.
#[derive(Clone, Default)]
pub(crate) struct Metadata {
    pub message_id: Option<String>,
    pub effort: Option<String>,
    pub speed: Option<String>,
}

impl Metadata {
    /// `mergeWorkflowAgentMetadata`.
    pub fn merge(&mut self, lines: &[Value]) {
        for entry in lines {
            if entry["type"] != "assistant" || entry["isApiErrorMessage"] == true {
                continue;
            }
            let id = named(&entry["message"]["id"]).map(str::to_owned);
            if id.is_none() || id != self.message_id {
                *self = Self {
                    message_id: id,
                    ..Self::default()
                };
            }
            if let Some(effort) = named(&entry["effort"]) {
                self.effort = Some(effort.to_owned());
            }
            if let Some(speed) = named(&entry["message"]["usage"]["speed"]) {
                self.speed = Some(speed.to_owned());
            }
        }
    }
}

/// The first reply a transcript holds so far.
#[derive(Default)]
struct FirstReply {
    cursor: Cursor,
    metadata: Metadata,
}

pub(crate) fn named(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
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
    pub fn locate(&self, task_id: &str) -> Option<PathBuf> {
        if !plain_id(task_id) {
            return None;
        }
        let name = format!("agent-{task_id}.jsonl");
        self.subagent_dirs()
            .into_iter()
            .map(|dir| dir.join(&name))
            .find(|path| path.is_file())
    }

    /// A workflow member's transcript.
    pub fn member(&self, dir: &str, agent_id: &str) -> Option<PathBuf> {
        plain_id(agent_id).then(|| Path::new(dir).join(format!("agent-{agent_id}.jsonl")))
    }

    /// `readWorkflowAgentTranscript`: the next complete lines past `cursor` and whether they are
    /// the last; `None` when the file cannot be read or lies outside Claude's projects.
    pub fn read_lines(&self, path: &Path, cursor: &mut Cursor) -> Option<(Vec<Value>, bool)> {
        use std::os::unix::fs::MetadataExt as _;
        if !path.is_absolute() {
            return None;
        }
        let root = self.config_dir.join("projects").canonicalize().ok()?;
        let path = path.canonicalize().ok()?;
        let regular = path.metadata().is_ok_and(|found| found.is_file());
        if !path.starts_with(&root)
            || path.extension().is_none_or(|kind| kind != "jsonl")
            || !regular
        {
            return None;
        }
        let mut file = std::fs::File::open(&path).ok()?;
        let found = file.metadata().ok()?;
        let identity = Some((found.dev(), found.ino()));
        let start = if cursor.file == identity && cursor.offset <= found.len() {
            cursor.offset
        } else {
            0
        };
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut written = Vec::new();
        file.take(READ_CAP).read_to_end(&mut written).ok()?;
        let complete = written
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        // A line longer than the cap is skipped, so the cursor can advance.
        let consumed = if complete == 0 && written.len() as u64 == READ_CAP {
            written.len()
        } else {
            complete
        };
        let next = start + consumed as u64;
        let drained = found.len() - start <= READ_CAP || next == cursor.offset;
        *cursor = Cursor {
            offset: next,
            file: identity,
        };
        let lines = written[..complete]
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .filter(|entry| {
                matches!(entry["type"].as_str(), Some("assistant" | "user"))
                    && entry["isMeta"] != true
                    && named(&entry["uuid"]).is_some()
            })
            .collect();
        Some((lines, drained))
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
        reply.metadata.effort
    }

    /// The transcript is there but its first reply is not written yet.
    pub fn unflushed(&self, task_id: &str) -> bool {
        if self.locate(task_id).is_none() {
            return false;
        }
        let mut reply = FirstReply::default();
        self.read_on(task_id, &mut reply) && reply.metadata.message_id.is_none()
    }

    /// `readSubagentTranscriptMetadata`: reads on to the first reply; false when the transcript
    /// cannot be read.
    fn read_on(&self, task_id: &str, reply: &mut FirstReply) -> bool {
        let Some(path) = self.locate(task_id) else {
            return false;
        };
        while reply.metadata.message_id.is_none() {
            let Some((lines, drained)) = self.read_lines(&path, &mut reply.cursor) else {
                return false;
            };
            reply.metadata.merge(&lines);
            if drained {
                break;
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
    polled: HashSet<String>,
    /// The running workflows (`stopTask` stops no other task).
    workflows: HashSet<String>,
    /// When Stop was asked for a workflow, in epoch milliseconds (`workflowStopRequestedAt`).
    stops: HashMap<String, i64>,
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

    pub fn set_workflow(&self, task_id: &str, running: bool) {
        let mut state = super::lock(&self.0);
        if running {
            state.workflows.insert(task_id.to_owned());
        } else {
            state.workflows.remove(task_id);
        }
    }

    /// Notes a workflow's Stop; false when no such workflow runs.
    pub fn stop_workflow(&self, task_id: &str) -> bool {
        let mut state = super::lock(&self.0);
        let runs = state.workflows.contains(task_id);
        if runs {
            state
                .stops
                .insert(task_id.to_owned(), crate::time::now_ms());
        }
        runs
    }

    pub fn forget_stop(&self, task_id: &str) {
        super::lock(&self.0).stops.remove(task_id);
    }

    pub fn stop_requested_at(&self, task_id: &str) -> Option<i64> {
        super::lock(&self.0).stops.get(task_id).copied()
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
            if reply.metadata.message_id.is_some() {
                if let Some(effort) = &reply.metadata.effort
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

pub(crate) fn transcript_frame(task_id: &str) -> Value {
    json!({"type": TRANSCRIPT_FRAME, "task_id": task_id})
}

/// Whether T3 added this frame to the CLI's stream.
pub(crate) fn is_added(frame: &Value) -> bool {
    frame["type"] == EFFORT_FRAME || frame["type"] == TRANSCRIPT_FRAME
}

/// `followWorkflowMemberTranscripts` and `followForkedSkillTranscript`: asks for a look at the
/// task's transcripts every second while it runs.
pub(crate) fn poll(running: Running, frames: WeakUnboundedSender<Value>, task_id: String) {
    if !super::lock(&running.0).polled.insert(task_id.clone()) {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(POLL).await;
            let runs = super::lock(&running.0).runs.contains_key(&task_id);
            let Some(frames) = frames.upgrade().filter(|_| runs) else {
                break;
            };
            let _ = UnboundedSender::send(&frames, transcript_frame(&task_id));
        }
        super::lock(&running.0).polled.remove(&task_id);
    });
}
