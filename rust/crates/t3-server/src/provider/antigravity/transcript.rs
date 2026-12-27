//! A child's own transcript as rows of its thread (`transcriptToSubagentEntries`,
//! `readAntigravitySubagentTranscript`): ACP tells nothing of what an Antigravity subagent does.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::super::acp_tools::ToolState;
use super::protocol;
use super::work::{Step, latest_model};
use crate::orchestration::native_child_work::Request;
use crate::orchestration::native_child_work::records;
use crate::orchestration::native_child_work::transcript::{self, capped};

const REASONING_CAP: usize = 16_000;
const MESSAGE_CAP: usize = 32_000;
const ERROR_CAP: usize = 4_000;
const TOOL_CAP: usize = 8_000;

/// `AcpSubagentTranscriptEntry`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    pub id: String,
    /// The conversation it is from: one call can run several children.
    pub child: String,
    pub at: Option<i64>,
    pub kind: Kind,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Kind {
    Reasoning {
        title: String,
        text: String,
        running: bool,
    },
    Assistant(String),
    User(String),
    Error(String),
    Tool {
        call: Box<ToolState>,
        /// The child ended without a result for it.
        interrupted: bool,
    },
}

/// What the children of one call did so far.
#[derive(Debug, Default)]
pub(crate) struct Transcript {
    pub entries: Vec<Entry>,
    pub model: Option<String>,
}

fn field(input: Option<&Map<String, Value>>, keys: &[&str]) -> Option<String> {
    let input = input?;
    keys.iter()
        .filter_map(|key| input.get(*key)?.as_str().map(str::trim))
        .find(|text| !text.is_empty())
        .map(str::to_owned)
}

fn raw_field<'a>(input: Option<&'a Map<String, Value>>, keys: &[&str]) -> Option<&'a str> {
    let input = input?;
    keys.iter().find_map(|key| input.get(*key)?.as_str())
}

/// The body of an inter-agent `<SYSTEM_MESSAGE>[Message] … content=…</SYSTEM_MESSAGE>`.
fn delivered(content: &str) -> Option<String> {
    const OPEN: &str = "<SYSTEM_MESSAGE>";
    let tagged = content.match_indices(OPEN).find_map(|(at, _)| {
        let rest = &content[at + OPEN.len()..];
        let body = rest.trim_start();
        let blank = &rest[..rest.len() - body.len()];
        (blank.contains('\n') && body.starts_with("[Message]")).then(|| {
            body.split("</SYSTEM_MESSAGE>")
                .next()
                .unwrap_or(body)
                .trim()
        })
    });
    let inner = tagged.or_else(|| {
        content
            .trim_start()
            .starts_with("[Message]")
            .then(|| content.trim())
    })?;
    let (_, text) = inner.split_once(" content=")?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A result without the `Created At:` and `Completed At:` lines agy puts before it.
fn clean_result(content: &str) -> Option<String> {
    static HEADER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:Created At|Completed At):\s+").expect("regex"));
    let lines: Vec<&str> = content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .skip_while(|line| HEADER.is_match(line))
        .collect();
    let cleaned = lines.join("\n").trim().to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn tool_status(result: Option<&Step>, finalize: bool) -> (&'static str, bool) {
    let open = if finalize {
        ("failed", true)
    } else {
        ("inProgress", false)
    };
    let Some(result) = result else {
        return open;
    };
    match result.state().as_str() {
        "ERROR" | "FAILED" | "CANCELED" | "CANCELLED" => ("failed", false),
        _ if result.is_running() => open,
        _ => ("completed", false),
    }
}

/// `transcriptToolCallToAcpState`.
fn tool(id: &str, name: &str, args: &Value, result: Option<&Step>, finalize: bool) -> Kind {
    let (status, interrupted) = tool_status(result, finalize);
    let input = args.as_object();
    let failure = result
        .and_then(|step| step.error.as_deref())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let content = result
        .and_then(|step| step.content.as_deref())
        .and_then(clean_result);
    let output = if status == "failed" {
        failure.or(content)
    } else {
        content.or(failure)
    };
    let output = output.map(|text| protocol::bound_text(&text, TOOL_CAP));
    let sanitized = protocol::sanitized(args);
    let summary = field(input, &["toolSummary"]);
    let name = name.trim();
    let lower = name.to_lowercase();
    let raw_input = sanitized.clone().map(|input| ("rawInput", input));
    let raw_output = output.map(|output| ("rawOutput", json!(output)));
    let located = |path: &Option<String>| {
        path.as_ref()
            .map(|path| ("locations", json!([{"path": path}])))
    };
    let own_title = || Some(summary.clone().unwrap_or_else(|| name.to_owned()));
    let mut command = None;
    let (kind, title, data) = match lower.as_str() {
        "read_file" | "view_file" | "view_file_outline" | "view_code_item" | "list_dir" => {
            let path = field(
                input,
                &[
                    "Path",
                    "AbsolutePath",
                    "File",
                    "DirectoryPath",
                    "path",
                    "file_path",
                    "filePath",
                ],
            );
            let title = if path.is_none() { own_title() } else { None };
            ("read", title, vec![raw_input, raw_output, located(&path)])
        }
        "edit_file"
        | "write_file"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content" => {
            let path = field(
                input,
                &[
                    "Path",
                    "TargetFile",
                    "AbsolutePath",
                    "path",
                    "file_path",
                    "filePath",
                ],
            );
            let old = raw_field(input, &["Target", "TargetContent", "old_str", "oldText"]);
            let new = raw_field(
                input,
                &[
                    "Replacement",
                    "ReplacementContent",
                    "Content",
                    "CodeContent",
                    "new_str",
                    "newText",
                ],
            );
            let diff = path.as_ref().zip(new).map(|(path, new)| {
                let mut diff = json!({"type": "diff", "path": path});
                if let Some(old) = old {
                    diff["oldText"] = json!(protocol::bound_text(old, TOOL_CAP));
                }
                diff["newText"] = json!(protocol::bound_text(new, TOOL_CAP));
                ("content", json!([diff]))
            });
            let title = if path.is_none() { own_title() } else { None };
            let fields = vec![raw_input, raw_output, located(&path), diff];
            ("edit", title, fields)
        }
        "run_command" | "bash" | "shell" => {
            command = field(
                input,
                &["CommandLine", "command_line", "commandLine", "command"],
            );
            let cwd = field(
                input,
                &[
                    "Cwd",
                    "WorkingDirectory",
                    "working_dir",
                    "workingDir",
                    "cwd",
                ],
            );
            let title = summary
                .clone()
                .or_else(|| command.clone())
                .or_else(own_title);
            let fields = vec![
                raw_input,
                raw_output,
                command.as_ref().map(|command| ("command", json!(command))),
                cwd.map(|cwd| ("cwd", json!(cwd))),
            ];
            ("execute", title, fields)
        }
        "grep_search" | "find_by_name" | "glob" | "ripgrep" => {
            let query = field(input, &["Query", "Pattern", "query", "pattern"]);
            let path = field(
                input,
                &[
                    "SearchPath",
                    "SearchDirectory",
                    "DirectoryPath",
                    "path",
                    "Path",
                ],
            );
            let mut searched = match sanitized {
                Some(Value::Object(input)) => input,
                _ => Map::new(),
            };
            if let Some(query) = &query {
                searched.insert("query".into(), json!(query));
                searched.insert("pattern".into(), json!(query));
            }
            if let Some(path) = &path {
                searched.insert("path".into(), json!(path));
            }
            let raw_input = Some(("rawInput", Value::Object(searched)));
            let fields = vec![raw_input, raw_output, located(&path)];
            ("search", summary.clone(), fields)
        }
        "search_web" | "web_search" => {
            let query = field(input, &["query", "Query", "search_query", "q"]);
            let mut searched = match sanitized {
                Some(Value::Object(input)) => input,
                _ => Map::new(),
            };
            if let Some(query) = query {
                searched.insert("query".into(), json!(query));
            }
            let fields = vec![
                Some(("title", json!("Web search"))),
                Some(("rawInput", Value::Object(searched))),
                raw_output,
            ];
            ("search", Some("Web search".to_owned()), fields)
        }
        "read_url_content" | "fetch_url" => {
            let url = field(input, &["Url", "url", "URL"]);
            (
                "fetch",
                own_title(),
                vec![raw_input, raw_output, located(&url)],
            )
        }
        _ => {
            let title = if name.starts_with("mcp_") {
                Some(format!("Run {name}"))
            } else {
                own_title()
            };
            ("other", title, vec![raw_input, raw_output])
        }
    };
    let data = data
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    Kind::Tool {
        call: Box::new(ToolState {
            id: id.to_owned(),
            kind: Some(kind.to_owned()),
            title,
            status: Some(status),
            command,
            detail: None,
            approval_command: None,
            data,
            changed_paths: Some(Vec::new()),
        }),
        interrupted,
    }
}

/// `transcriptToSubagentEntries`.
fn entries(
    contents: &str,
    prompt: &str,
    child: &str,
    label: Option<&str>,
    finalize: bool,
    truncated: bool,
) -> Vec<Entry> {
    let steps = Step::all(contents);
    let label = label.map(str::trim).filter(|label| !label.is_empty());
    let prompt = prompt.trim();
    let mut entries = Vec::new();
    let mut head_cut_off = truncated;
    let mut index = 0;
    while let Some(step) = steps.get(index) {
        index += 1;
        // Results at the head of a tail belong to a planner step that was cut off, so a failed one
        // is that step's failed call and not an error of its own.
        if step.kind == "CHECKPOINT" || (head_cut_off && step.is_result()) {
            continue;
        }
        head_cut_off = false;
        let mut push = |suffix: &str, at: Option<i64>, kind: Kind| {
            entries.push(Entry {
                id: format!("{child}:step:{}:{suffix}", step.index),
                child: child.to_owned(),
                at,
                kind,
            });
        };
        let content = step.content.as_deref().map(str::trim).unwrap_or_default();
        match step.kind.as_str() {
            "SYSTEM_MESSAGE" => {
                let launch = prompt.is_empty()
                    || step
                        .content
                        .as_deref()
                        .is_some_and(|content| content.contains(prompt));
                if step.index == 0 && launch {
                    continue;
                }
                if let Some(text) = step.content.as_deref().and_then(delivered) {
                    push("user", step.at, Kind::User(capped(&text, MESSAGE_CAP)));
                }
            }
            "USER_INPUT" => {
                if !content.is_empty() {
                    push("user", step.at, Kind::User(capped(content, MESSAGE_CAP)));
                }
            }
            "ERROR_MESSAGE" => {
                let message = step.error.as_deref().map_or(content, str::trim);
                if !message.is_empty() {
                    push("error", step.at, Kind::Error(capped(message, ERROR_CAP)));
                }
            }
            "PLANNER_RESPONSE" => {
                let thinking = step.thinking.as_deref().map(str::trim).unwrap_or_default();
                if !thinking.is_empty() {
                    let kind = Kind::Reasoning {
                        title: label.map_or_else(
                            || "Thinking".into(),
                            |label| format!("{label} · Thinking"),
                        ),
                        text: capped(thinking, REASONING_CAP),
                        running: !finalize && step.is_running(),
                    };
                    push("thinking", step.at, kind);
                }
                if !content.is_empty() {
                    let text = capped(content, MESSAGE_CAP);
                    let text = match label {
                        Some(label) => format!("**{label}**\n\n{text}"),
                        None => text,
                    };
                    push("assistant", step.at, Kind::Assistant(text));
                }
                // Each call's result is one of the steps up to the conversation's next one.
                let mut results = Vec::new();
                while results.len() < step.calls.len()
                    && let Some(next) = steps.get(index)
                {
                    if next.is_result() {
                        results.push(next);
                    } else if next.kind != "CHECKPOINT" {
                        break;
                    }
                    index += 1;
                }
                for (number, (name, args)) in step.calls.iter().enumerate() {
                    let result = results.get(number).copied();
                    let suffix = format!("tool:{number}");
                    let id = format!("{child}:step:{}:{suffix}", step.index);
                    let at = result.and_then(|result| result.at).or(step.at);
                    push(&suffix, at, tool(&id, name, args, result, finalize));
                }
            }
            _ if step.state() == "ERROR" => {
                let message = step
                    .error
                    .clone()
                    .or_else(|| step.content.as_deref().and_then(clean_result))
                    .unwrap_or_default();
                let message = message.trim();
                if !message.is_empty() {
                    push("error", step.at, Kind::Error(capped(message, ERROR_CAP)));
                }
            }
            _ => {}
        }
    }
    entries
}

/// What the children `request` launched did; nothing unless agy's records prove which they are.
pub(crate) fn read(
    profile: &Path,
    request: &Request,
    child_session: Option<&str>,
    finalize: bool,
) -> Transcript {
    if !records::is_native_id(&request.root_session_id) {
        return Transcript::default();
    }
    let Ok(profile) = std::fs::canonicalize(profile) else {
        return Transcript::default();
    };
    let Ok(Some(record)) = records::resolve(&profile, request, child_session) else {
        return Transcript::default();
    };
    let cap = transcript::byte_cap(record.children.len());
    let batch = record.children.len() > 1;
    let mut read = Vec::new();
    let mut models = Vec::new();
    for (index, child) in record.children.iter().enumerate() {
        let Some(tail) = transcript::tail(&profile, child, cap) else {
            continue;
        };
        let launch = record.launches.get(index);
        let role = launch
            .map(|launch| launch.role.as_str())
            .unwrap_or_default();
        let id = child.conversation_id.as_str();
        let label = batch.then_some(if role.is_empty() { id } else { role });
        let prompt = launch.map_or(request.launch.prompt.as_str(), |launch| &launch.prompt);
        // A row without a time takes the one before it.
        let mut last = 0;
        for entry in entries(&tail.contents, prompt, id, label, finalize, tail.truncated) {
            last = entry.at.unwrap_or(last);
            read.push((last, entry));
        }
        if let Some(model) = latest_model(&Step::all(&tail.contents))
            && !models.contains(&model)
        {
            models.push(model);
        }
    }
    if batch {
        read.sort_by_key(|(at, _)| *at);
    }
    Transcript {
        entries: read.into_iter().map(|(_, entry)| entry).collect(),
        // A batch's children share one record, so it names a model only when they agree.
        model: models.pop().filter(|_| models.is_empty()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_take_the_results_that_follow_them() {
        let contents = [
            json!({"step_index": 0, "type": "SYSTEM_MESSAGE", "content": "Task: look"}),
            json!({"step_index": 1, "type": "PLANNER_RESPONSE", "thinking": "Hm", "content": "On it",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "\"ls\""}},
                    {"name": "view_file", "args": {"AbsolutePath": "\"/a\""}}]}),
            json!({"step_index": 2, "type": "GENERIC", "status": "DONE",
                "content": "Created At: now\nfiles"}),
            json!({"step_index": 3, "type": "SYSTEM_MESSAGE",
                "content": "<SYSTEM_MESSAGE>\n[Message] sender=x content=go on\n</SYSTEM_MESSAGE>"}),
        ]
        .map(|line| line.to_string())
        .join("\n");
        let read = entries(&contents, "look", "c", None, true, false);
        let ids: Vec<&str> = read.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "c:step:1:thinking",
                "c:step:1:assistant",
                "c:step:1:tool:0",
                "c:step:1:tool:1",
                "c:step:3:user"
            ]
        );
        let Kind::Tool { call, interrupted } = &read[2].kind else {
            panic!("a call");
        };
        assert_eq!(
            (call.command.as_deref(), call.status, *interrupted),
            (Some("ls"), Some("completed"), false)
        );
        assert_eq!(call.data["rawOutput"], "files");
        assert!(matches!(
            &read[3].kind,
            Kind::Tool {
                interrupted: true,
                ..
            }
        ));
        assert_eq!(read[4].kind, Kind::User("go on".into()));
    }
}
