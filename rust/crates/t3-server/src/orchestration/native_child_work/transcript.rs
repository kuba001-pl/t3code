//! A child's transcript, as the steps the client lists.

use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::records::{Child, managed_path};

pub(crate) const TRANSCRIPT_CAP: u64 = 256 * 1024;
/// Shared by a batch, so the answer stays small however many children ran.
const BATCH_CAP: u64 = 512 * 1024;
const STEP_TEXT_CAP: usize = 4_000;
const TOOL_INPUT_CAP: usize = 1_000;

pub(super) struct Transcript {
    pub steps: Vec<Value>,
    pub truncated: bool,
}

pub(crate) fn byte_cap(children: usize) -> u64 {
    TRANSCRIPT_CAP.min(BATCH_CAP / children.max(1) as u64)
}

/// The end of a transcript, from the start of a line.
pub(crate) struct Tail {
    pub contents: String,
    /// Earlier steps were cut off.
    pub truncated: bool,
    /// The whole file's size.
    pub size: u64,
}

pub(super) fn read(profile: &Path, child: &Child, prompt: &str, cap: u64) -> Option<Transcript> {
    let tail = tail(profile, child, cap)?;
    Some(Transcript {
        steps: steps(&tail.contents, prompt.trim()),
        truncated: tail.truncated,
    })
}

/// Reads at the named child's own path and nowhere else.
pub(crate) fn tail(profile: &Path, child: &Child, cap: u64) -> Option<Tail> {
    let path = managed_path(
        profile,
        &[
            "antigravity-acp",
            "brain",
            &child.conversation_id,
            ".system_generated",
            "logs",
            "transcript.jsonl",
        ],
        true,
    )?;
    if let Some(uri) = &child.log_uri {
        let named = url::Url::parse(uri).ok()?.to_file_path().ok()?;
        if std::fs::canonicalize(named).ok()? != path {
            return None;
        }
    }
    let nofollow = i32::try_from(rustix::fs::OFlags::NOFOLLOW.bits()).ok()?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nofollow)
        .open(&path)
        .ok()?;
    let stat = file.metadata().ok().filter(std::fs::Metadata::is_file)?;
    let tail_start = stat.len().saturating_sub(cap);
    // One extra byte tells whether the retained tail starts on a line boundary.
    let read_start = tail_start.saturating_sub(1);
    file.seek(SeekFrom::Start(read_start)).ok()?;
    let mut bytes = Vec::new();
    file.take(stat.len() - read_start)
        .read_to_end(&mut bytes)
        .ok()?;
    let truncated = tail_start > 0;
    let start = if truncated {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |newline| newline + 1)
    } else {
        0
    };
    Some(Tail {
        contents: String::from_utf8_lossy(&bytes[start..]).into_owned(),
        truncated,
        size: stat.len(),
    })
}

fn steps(contents: &str, launch_prompt: &str) -> Vec<Value> {
    contents
        .split('\n')
        .filter_map(|line| step(line, launch_prompt))
        .collect()
}

fn step(line: &str, launch_prompt: &str) -> Option<Value> {
    let line: Value = serde_json::from_str(line).ok()?;
    let line = line.as_object()?;
    let text = |key: &str| match line.get(key) {
        None => Some(None),
        Some(Value::String(text)) => Some(Some(text.as_str())),
        Some(_) => None,
    };
    let index = line.get("step_index")?;
    let number = index
        .as_f64()
        .filter(|number| *number >= 0.0 && number.fract() == 0.0)?;
    let kind = text("type")??;
    let (status, content, failure) = (text("status")?, text("content")?, text("error")?);
    for key in ["source", "created_at", "thinking", "model"] {
        text(key)?;
    }
    let mut calls = Vec::new();
    if let Some(listed) = line.get("tool_calls") {
        for call in listed.as_array()? {
            let input = arguments(call.get("args")).to_string();
            calls.push(json!({
                "name": call.get("name")?.as_str()?,
                "input": capped(&input, TOOL_INPUT_CAP),
            }));
        }
    }
    // The runtime's envelope around the launch prompt, which the view already shows.
    if number == 0.0
        && kind == "SYSTEM_MESSAGE"
        && !launch_prompt.is_empty()
        && content.is_some_and(|content| content.contains(launch_prompt))
    {
        return None;
    }
    Some(json!({
        "index": index,
        "type": kind,
        "status": status,
        "text": content.or(failure).map(|text| capped(text, STEP_TEXT_CAP)),
        "toolCalls": calls,
    }))
}

/// The runtime records each argument's value as JSON text.
pub(crate) fn arguments(args: Option<&Value>) -> Value {
    match args {
        Some(Value::Object(args)) => Value::Object(
            args.iter()
                .map(|(key, value)| {
                    let decoded = value
                        .as_str()
                        .and_then(|text| serde_json::from_str(text).ok())
                        .unwrap_or_else(|| value.clone());
                    (key.clone(), decoded)
                })
                .collect::<Map<_, _>>(),
        ),
        None | Some(Value::Null) => json!({}),
        Some(other) => other.clone(),
    }
}

pub(crate) fn capped(text: &str, limit: usize) -> String {
    let kept = crate::mcp_oauth::utf16_prefix(text, limit);
    if kept.len() == text.len() {
        text.to_owned()
    } else {
        format!("{kept}…")
    }
}
