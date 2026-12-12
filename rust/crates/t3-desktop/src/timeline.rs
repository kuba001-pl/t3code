//! Turns a thread's visible turn items into timeline rows the way the web app does
//! (`apps/web/src/session-logic.ts`, `components/chat/MessagesTimeline.logic.ts`,
//! `client-runtime/src/work-log/presentation.ts`): work entries of one run group under a
//! summary, a finished run folds behind "Worked for …", and the live run shows "Working for …".
//!
//! Pure and cheap: rows hold indexes into `ThreadDetail::rows`, so re-deriving after a streamed
//! token clones no text. [`diff`] turns two derivations into one list splice.

use std::collections::HashSet;
use std::ops::Range;

use serde_json::Value;
use t3_client::store::{ThreadDetail, item_request_id};
use t3_client::t3_protocol::common::RunStatus;
use t3_client::t3_protocol::thread::{ItemStatus, TurnItem, TurnItemBody};

use crate::time;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    User(usize),
    Assistant(usize),
    /// "Working for {timer}" under the live run's prompt.
    Working {
        started_at: Option<String>,
    },
    /// A finished run's work, folded: "Worked for 5.2s".
    Fold {
        run_id: String,
        label: String,
        expanded: bool,
    },
    /// One work entry on its own line.
    Entry(usize),
    /// Several entries under a summary ("Ran 2 commands and read 1 file").
    Group {
        key: String,
        entries: Vec<usize>,
        summary: String,
        expanded: bool,
    },
    /// A pending approval card.
    Approval(usize),
    /// "Run interrupted Stopped by user".
    Interrupted(usize),
    /// An answered question: the question, then the answer.
    Answered(usize),
    /// One tool entry shown by its group's summary ("Ran 1 command"): its approval folded in.
    Summarized {
        entry: usize,
        summary: String,
    },
    /// The footer (copy, fork, reply, time) of a stopped run's last reply, after its work rows.
    Meta(usize),
    /// Brain row while the run has nothing else live to show.
    Thinking,
}

/// What [`derive`] needs besides the detail.
pub struct Context<'a> {
    pub expanded: &'a HashSet<String>,
}

/// `turnItemIsWorkspacePreparation`: the "Preparing workspace" step the web app hides unless
/// it carries deferred work.
fn is_workspace_preparation(item: &TurnItem) -> bool {
    match &item.body {
        TurnItemBody::CommandExecution { input, extra } => {
            input == "Preparing workspace" && !extra.contains_key("deferredWork")
        }
        _ => false,
    }
}

fn is_work(item: &TurnItem) -> bool {
    !is_workspace_preparation(item)
        && !matches!(
            item.body,
            TurnItemBody::UserMessage { .. } | TurnItemBody::AssistantMessage { .. }
        )
        && !matches!(
            item.body.type_name(),
            "checkpoint" | "run_interrupt_request" | "run_interrupt_result"
        )
}

/// Standalone work entries never join a group (`MessagesTimeline.logic.ts:2343`).
fn is_standalone(item: &TurnItem, detail: &ThreadDetail) -> bool {
    match &item.body {
        TurnItemBody::ApprovalRequest { request_id, .. } => detail.is_pending(request_id),
        _ => matches!(
            item.body.type_name(),
            "todo_list" | "error" | "system_notice" | "notification"
        ),
    }
}

fn visible_in_group(item: &TurnItem, live: bool) -> bool {
    match &item.body {
        TurnItemBody::Reasoning { text, .. } => !text.trim().is_empty(),
        // A settled approval leaves no row of its own; its command row tells the story.
        TurnItemBody::ApprovalRequest { .. } => false,
        _ => live || !matches!(item.base.status, ItemStatus::Running | ItemStatus::Idle),
    }
}

pub fn derive(detail: &ThreadDetail, context: &Context<'_>) -> Vec<Row> {
    let live_run = detail.active_run().map(|run| run.id.clone());
    let mut out: Vec<Row> = Vec::new();
    let mut group: Vec<usize> = Vec::new();
    let mut group_run: Option<String> = None;
    // A settled approval in the group: a lone entry then reads as the group's summary.
    let mut group_approved = false;
    let mut last_reply: Option<usize> = None;
    let flush =
        |out: &mut Vec<Row>, group: &mut Vec<usize>, run: &Option<String>, approved: &mut bool| {
            let had_approval = std::mem::take(approved);
            if group.is_empty() {
                return;
            }
            let entries = std::mem::take(group);
            if entries.len() == 1 && had_approval {
                out.push(Row::Summarized {
                    entry: entries[0],
                    summary: summarize(&entries, detail),
                });
            } else if entries.len() == 1 {
                out.push(Row::Entry(entries[0]));
            } else {
                let key = format!("group:{}:{}", run.as_deref().unwrap_or(""), entries[0]);
                let summary = summarize(&entries, detail);
                out.push(Row::Group {
                    expanded: context.expanded.contains(&key),
                    key,
                    entries,
                    summary,
                });
            }
        };

    // Runs that ended get a fold right after their prompt; record where each prompt sits.
    let mut current_run: Option<String> = None;
    let mut fold_at: Option<(usize, String)> = None;
    let mut folds: Vec<(usize, String, usize)> = Vec::new();
    for (ix, row) in detail.rows.iter().enumerate() {
        let item = &row.item;
        let run = item.base.run_id.clone();
        if run != current_run {
            flush(&mut out, &mut group, &group_run, &mut group_approved);
            push_meta(
                &mut out,
                last_reply.take(),
                current_run.as_ref() == live_run.as_ref(),
            );
            if let Some((at, run_id)) = fold_at.take() {
                folds.push((at, run_id, out.len()));
            }
            current_run = run.clone();
        }
        let live = run.is_some() && run == live_run;
        match &item.body {
            // The answer to a question folds into the question's row.
            TurnItemBody::UserMessage { message_id, .. }
                if message_id.starts_with("async-answer:") => {}
            TurnItemBody::UserInputRequest { extra, .. }
                if extra.contains_key("questionAnswer") =>
            {
                flush(&mut out, &mut group, &group_run, &mut group_approved);
                out.push(Row::Answered(ix));
            }
            TurnItemBody::UserMessage { .. } => {
                flush(&mut out, &mut group, &group_run, &mut group_approved);
                out.push(Row::User(ix));
                if let Some(run_id) = &run
                    && live
                {
                    let started_at = detail
                        .runs
                        .iter()
                        .find(|candidate| &candidate.id == run_id)
                        .and_then(|candidate| {
                            candidate
                                .started_at
                                .clone()
                                .or_else(|| Some(candidate.requested_at.clone()))
                        });
                    out.push(Row::Working { started_at });
                } else if let Some(run_id) = &run {
                    fold_at = Some((out.len(), run_id.clone()));
                }
            }
            TurnItemBody::AssistantMessage { .. } => {
                flush(&mut out, &mut group, &group_run, &mut group_approved);
                out.push(Row::Assistant(ix));
                last_reply = Some(ix);
            }
            _ if item.body.type_name() == "run_interrupt_result" => {
                flush(&mut out, &mut group, &group_run, &mut group_approved);
                out.push(Row::Interrupted(ix));
            }
            _ if !is_work(item) => {}
            _ if is_standalone(item, detail) => {
                flush(&mut out, &mut group, &group_run, &mut group_approved);
                out.push(match &item.body {
                    TurnItemBody::ApprovalRequest { .. } => Row::Approval(ix),
                    _ => Row::Entry(ix),
                });
            }
            _ => {
                if visible_in_group(item, live) {
                    group_run = run.clone();
                    group.push(ix);
                } else if matches!(item.body, TurnItemBody::ApprovalRequest { .. }) {
                    group_approved = true;
                }
            }
        }
    }
    flush(&mut out, &mut group, &group_run, &mut group_approved);
    push_meta(
        &mut out,
        last_reply.take(),
        current_run.as_ref() == live_run.as_ref(),
    );
    if let Some((at, run_id)) = fold_at.take() {
        folds.push((at, run_id, out.len()));
    }
    if let Some(live_run) = &live_run {
        let has_live_activity = out
            .last()
            .is_some_and(|row| !matches!(row, Row::User(_) | Row::Working { .. }));
        let pending_card = detail.pending_cards().next().is_some();
        let live_rows = detail.rows.iter().any(|row| {
            row.item.base.run_id.as_deref() == Some(live_run.as_str()) && is_work(&row.item)
        });
        if !has_live_activity && !pending_card && !live_rows {
            out.push(Row::Thinking);
        }
    }
    apply_folds(out, folds, detail, context)
}

/// A finished run whose last reply is followed by work rows gets that reply's footer last.
fn push_meta(out: &mut Vec<Row>, reply: Option<usize>, live: bool) {
    if let Some(reply) = reply
        && !live
        && out.last() != Some(&Row::Assistant(reply))
    {
        out.push(Row::Meta(reply));
    }
}

/// Replaces each finished run's rows (bar its last reply) with a fold row, unless expanded.
fn apply_folds(
    rows: Vec<Row>,
    folds: Vec<(usize, String, usize)>,
    detail: &ThreadDetail,
    context: &Context<'_>,
) -> Vec<Row> {
    if folds.is_empty() {
        return rows;
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut cursor = 0;
    for (start, run_id, end) in folds {
        out.extend(rows[cursor..start].iter().cloned());
        let run = detail.runs.iter().find(|run| run.id == run_id);
        let stopped = run
            .is_some_and(|run| matches!(run.status, RunStatus::Interrupted | RunStatus::Cancelled));
        let body = &rows[start..end];
        let terminal = body
            .iter()
            .rposition(|row| matches!(row, Row::Assistant(_)));
        // Answered questions stay out of the fold (`deriveTurnFolds`).
        let kept = |row: &Row| matches!(row, Row::Assistant(_) | Row::Answered(_));
        let foldable = !stopped && terminal.is_some() && body.iter().any(|row| !kept(row));
        if !foldable {
            out.extend(body.iter().cloned());
            cursor = end;
            continue;
        }
        let key = format!("fold:{run_id}");
        let expanded = context.expanded.contains(&key);
        let label = match run.and_then(run_duration) {
            Some(duration) => format!("Worked for {}", time::format_duration(duration)),
            None => "Worked".to_owned(),
        };
        out.push(Row::Fold {
            run_id,
            label,
            expanded,
        });
        for (offset, row) in body.iter().enumerate() {
            if expanded || Some(offset) == terminal || matches!(row, Row::Answered(_)) {
                out.push(row.clone());
            }
        }
        cursor = end;
    }
    out.extend(rows[cursor..].iter().cloned());
    out
}

fn run_duration(run: &t3_client::t3_protocol::thread::Run) -> Option<f64> {
    let started = time::parse_iso_ms(run.started_at.as_deref()?)?;
    let completed = time::parse_iso_ms(run.completed_at.as_deref()?)?;
    Some((completed - started).max(0) as f64 / 1000.)
}

fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        one.to_string()
    } else {
        many.replace("{n}", &count.to_string())
    }
}

/// `summarizeToolGroup`: per-action counts, two clauses at most.
fn summarize(entries: &[usize], detail: &ThreadDetail) -> String {
    let mut commands = 0;
    let mut reads = 0;
    let mut changes = 0;
    let mut searches = 0;
    let mut tools = 0;
    let mut thoughts = 0;
    for &ix in entries {
        let item = &detail.rows[ix].item;
        match item.body.type_name() {
            "command_execution" => commands += 1,
            "file_change" => changes += 1,
            "web_search" => searches += 1,
            "reasoning" => thoughts += 1,
            "approval_request" | "user_input_request" => {}
            "dynamic_tool" if tool_name(item) == Some("Read") => reads += 1,
            _ => tools += 1,
        }
    }
    if commands + reads + changes + searches + tools == 0 {
        return if thoughts > 1 {
            format!("Thought (×{thoughts})")
        } else {
            "Thought".into()
        };
    }
    let mut clauses: Vec<String> = Vec::new();
    for (count, one, many) in [
        (commands, "Ran 1 command", "Ran {n} commands"),
        (reads, "Read 1 file", "Read {n} files"),
        (changes, "Changed 1 file", "Changed {n} files"),
        (searches, "Searched the web", "Searched the web {n} times"),
        (tools, "Used 1 tool", "Used {n} tools"),
    ] {
        if count > 0 {
            clauses.push(plural(count, one, many));
        }
    }
    let other = clauses.len().saturating_sub(2);
    clauses.truncate(2);
    let mut text = clauses[0].clone();
    if let Some(second) = clauses.get(1) {
        text.push_str(" and ");
        text.push_str(&lowercase_first(second));
    }
    if other > 0 {
        text.push_str(&format!(", performed {other} other actions"));
    }
    text
}

fn lowercase_first(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_lowercase().chain(chars).collect())
        .unwrap_or_default()
}

fn str_field<'a>(fields: &'a serde_json::Map<String, Value>, name: &str) -> Option<&'a str> {
    fields.get(name).and_then(Value::as_str)
}

fn tool_name(item: &TurnItem) -> Option<&str> {
    match &item.body {
        TurnItemBody::Other(fields) => str_field(fields, "toolName"),
        _ => None,
    }
}

/// `formatWorkspaceRelativePath`: under the root, `{rootFolder}/{relative}`.
pub fn display_path(path: &str, root: &str) -> String {
    let root = root.trim_end_matches('/');
    let folder = root.rsplit('/').next().unwrap_or(root);
    if let Some(relative) = path
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        format!("{folder}/{relative}")
    } else if !path.starts_with('/') && !folder.is_empty() {
        format!("{folder}/{path}")
    } else {
        path.to_owned()
    }
}

/// The program a command line runs, for "Running printf".
fn program(command: &str) -> Option<&str> {
    let first = command.split_whitespace().next()?;
    Some(first.rsplit('/').next().unwrap_or(first))
}

/// Icon, label and muted detail for one work entry (`workEntryDisplayLabel`).
pub fn entry_label(
    item: &TurnItem,
    live: bool,
    root: &str,
) -> (&'static str, String, Option<String>) {
    let running = matches!(
        item.base.status,
        ItemStatus::Running | ItemStatus::Pending | ItemStatus::Waiting
    );
    match &item.body {
        TurnItemBody::Reasoning { text, .. } => {
            let preview = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let label = if preview.is_empty() {
                if running { "Thinking" } else { "Thought" }.to_owned()
            } else {
                preview
            };
            ("brain", label, None)
        }
        TurnItemBody::CommandExecution { input, .. } => {
            let verb = match item.base.status {
                ItemStatus::Failed => "Failed",
                ItemStatus::Cancelled | ItemStatus::Interrupted => "Stopped",
                _ if running => "Running",
                _ => "Ran",
            };
            // Live rows name the program; settled ones show the command line.
            let label = if live || running {
                match program(input) {
                    Some(program) => format!("{verb} {program}"),
                    None => format!("{verb} command"),
                }
            } else {
                input.clone()
            };
            ("terminal", label, None)
        }
        TurnItemBody::ApprovalRequest { .. } => {
            ("message-circle", "Approval requested".into(), None)
        }
        TurnItemBody::UserInputRequest { .. } => {
            let label = if running {
                "Input requested"
            } else {
                "Answered questions"
            };
            ("message-circle", label.into(), None)
        }
        TurnItemBody::Other(fields) => match str_field(fields, "type").unwrap_or("") {
            "file_change" => {
                let label = match str_field(fields, "fileName") {
                    Some(path) if live => display_path(path, root),
                    _ => "Changed 1 file".into(),
                };
                ("square-pen", label, None)
            }
            "dynamic_tool" => {
                let name = str_field(fields, "toolName").unwrap_or("");
                let input = fields.get("input");
                let path = input
                    .and_then(|input| input.get("path").or_else(|| input.get("file_path")))
                    .and_then(Value::as_str);
                match (name, path) {
                    ("Read", Some(path)) => {
                        ("eye", format!("Read {}", display_path(path, root)), None)
                    }
                    _ => (
                        "wrench",
                        item.base.title.clone().unwrap_or_else(|| {
                            if name.is_empty() {
                                "Tool call".into()
                            } else {
                                name.to_owned()
                            }
                        }),
                        None,
                    ),
                }
            }
            "todo_list" => {
                let steps = fields.get("steps").and_then(Value::as_array);
                let status = |step: &Value, wanted: &str| {
                    step.get("status").and_then(Value::as_str) == Some(wanted)
                };
                let total = steps.map_or(0, Vec::len);
                let done = steps.map_or(0, |steps| {
                    steps
                        .iter()
                        .filter(|step| status(step, "completed"))
                        .count()
                });
                let current = steps.and_then(|steps| {
                    steps
                        .iter()
                        .find(|step| status(step, "running"))
                        .or_else(|| steps.iter().find(|step| status(step, "pending")))
                        .and_then(|step| step.get("text").and_then(Value::as_str))
                });
                let label = match current {
                    Some(current) => format!("Tasks {done}/{total} · {current}"),
                    None => format!("Tasks {done}/{total}"),
                };
                ("list-todo", label, None)
            }
            "web_search" => ("globe", "Searched the web".into(), None),
            other => (
                "circle-alert",
                item.base.title.clone().unwrap_or_else(|| other.to_owned()),
                str_field(fields, "message").map(str::to_owned),
            ),
        },
        _ => ("circle-dot", item.body.type_name().to_owned(), None),
    }
}

/// `(question, answer)` lines for an answered question row.
pub fn answered_lines(item: &TurnItem) -> Vec<(String, String)> {
    let TurnItemBody::UserInputRequest {
        questions, extra, ..
    } = &item.body
    else {
        return Vec::new();
    };
    let answers = extra
        .get("questionAnswer")
        .and_then(|answer| answer.get("answers"))
        .and_then(Value::as_object);
    questions
        .iter()
        .map(|question| {
            let answer = answers
                .and_then(|answers| answers.get(&question.id))
                .map(|answer| match answer {
                    Value::String(text) => text.clone(),
                    Value::Array(values) => values
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            (question.question.clone(), answer)
        })
        .collect()
}

/// Whether a row's item belongs to the live run.
pub fn is_live(item: &TurnItem, detail: &ThreadDetail) -> bool {
    detail
        .active_run()
        .is_some_and(|run| item.base.run_id.as_deref() == Some(run.id.as_str()))
}

/// A row's identity plus what changes its look, for [`diff`].
fn signature(row: &Row, detail: &ThreadDetail) -> (Row, String) {
    let version = |ix: usize| {
        let item = &detail.rows[ix].item;
        let pending = item_request_id(item).is_some_and(|id| detail.is_pending(id));
        format!(
            "{}:{}:{:?}:{pending}",
            item.base.id, item.base.updated_at, item.base.status
        )
    };
    let stamp = match row {
        Row::User(ix)
        | Row::Assistant(ix)
        | Row::Entry(ix)
        | Row::Approval(ix)
        | Row::Interrupted(ix)
        | Row::Answered(ix)
        | Row::Meta(ix)
        | Row::Summarized { entry: ix, .. } => version(*ix),
        Row::Group { entries, .. } => entries
            .iter()
            .map(|ix| version(*ix))
            .collect::<Vec<_>>()
            .join(","),
        _ => String::new(),
    };
    (row.clone(), stamp)
}

/// The smallest splice that turns `old` into `new` (rows compared with their item versions).
pub fn diff(old: &[(Row, String)], new: &[(Row, String)]) -> Option<(Range<usize>, usize)> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    Some((prefix..old.len() - suffix, new.len() - suffix - prefix))
}

pub fn signatures(rows: &[Row], detail: &ThreadDetail) -> Vec<(Row, String)> {
    rows.iter().map(|row| signature(row, detail)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use t3_client::t3_protocol::thread::ThreadStreamItem;

    /// The first thread snapshot in a captured fixture (`t3-protocol/tests/fixtures`).
    fn fixture_detail(name: &str) -> ThreadDetail {
        let path = format!(
            "{}/../t3-protocol/tests/fixtures/{name}.ndjson",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read_to_string(path).expect("fixture");
        for line in text.lines() {
            let record: Value = serde_json::from_str(line).expect("record");
            let Ok(frame) = serde_json::from_str::<Value>(record["frame"].as_str().unwrap_or(""))
            else {
                continue;
            };
            for value in frame["values"].as_array().into_iter().flatten() {
                if value["kind"] == "snapshot" && value.get("projection").is_some() {
                    let item: ThreadStreamItem =
                        serde_json::from_value(value.clone()).expect("snapshot");
                    if let ThreadStreamItem::Snapshot(snapshot) = item {
                        return ThreadDetail::from_snapshot(*snapshot);
                    }
                }
            }
        }
        panic!("no thread snapshot in {name}")
    }

    #[test]
    fn a_finished_run_folds_behind_its_duration() {
        let detail = fixture_detail("turn-dispatch-decline");
        let expanded = HashSet::new();
        let rows = derive(
            &detail,
            &Context {
                expanded: &expanded,
            },
        );
        assert!(matches!(rows[0], Row::User(_)));
        let Row::Fold {
            label, expanded, ..
        } = &rows[1]
        else {
            panic!("fold after the prompt: {rows:?}")
        };
        assert!(label.starts_with("Worked for "), "{label}");
        assert!(!expanded);
        // Only the run's last reply stays out of the fold.
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(matches!(rows[2], Row::Assistant(_)));

        let open: HashSet<String> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Fold { run_id, .. } => Some(format!("fold:{run_id}")),
                _ => None,
            })
            .collect();
        let unfolded = derive(&detail, &Context { expanded: &open });
        assert!(unfolded.len() > rows.len());
        assert!(
            unfolded
                .iter()
                .any(|row| matches!(row, Row::Group { .. } | Row::Entry(_)))
        );
    }

    #[test]
    fn paths_are_shown_from_the_workspace_folder() {
        assert_eq!(
            display_path("/tmp/m5-scratch/package.json", "/tmp/m5-scratch"),
            "m5-scratch/package.json"
        );
        assert_eq!(
            display_path("src/a.ts", "/tmp/m5-scratch/"),
            "m5-scratch/src/a.ts"
        );
        assert_eq!(display_path("/etc/hosts", "/tmp/m5-scratch"), "/etc/hosts");
    }

    /// `runs` copies of the fixture's finished run, the last one still streaming its reply.
    fn long_thread(runs: u64) -> ThreadDetail {
        let template = fixture_detail("turn-dispatch-decline");
        let mut detail = template.clone();
        detail.runs.clear();
        detail.items.clear();
        detail.rows.clear();
        for run_ix in 1..=runs {
            let mut run = serde_json::to_value(&template.runs[0]).unwrap();
            let run_id = format!("run:synthetic:{run_ix}");
            run["id"] = run_id.clone().into();
            run["ordinal"] = run_ix.into();
            let last = run_ix == runs;
            if last {
                run["status"] = "running".into();
                run["completedAt"] = Value::Null;
            }
            detail.runs.push(serde_json::from_value(run).unwrap());
            let count = template.rows.len();
            for (k, row) in template.rows.iter().enumerate() {
                let mut item = serde_json::to_value(&row.item).unwrap();
                let id = format!("{}#{run_ix}", row.item.base.id);
                item["id"] = id.clone().into();
                item["runId"] = run_id.clone().into();
                item["ordinal"] = (run_ix * 1_000_000 + k as u64).into();
                if last && k == count - 1 {
                    item["type"] = "assistant_message".into();
                    item["messageId"] = format!("message#{run_ix}").into();
                    item["text"] = "".into();
                    item["streaming"] = true.into();
                    item["status"] = "running".into();
                }
                let item: TurnItem = serde_json::from_value(item).unwrap();
                detail.items.push(item.clone());
                detail
                    .rows
                    .push(t3_client::t3_protocol::thread::ProjectedTurnItem {
                        position: detail.rows.len() as u64,
                        visibility: "local".into(),
                        source_thread_id: item.base.thread_id.clone(),
                        source_item_id: id,
                        item,
                    });
            }
        }
        detail
    }

    /// Streaming cost over a long thread: store apply plus the timeline update, per delta.
    /// `cargo test -p t3-desktop --lib streaming_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "timing measurement, run by hand"]
    fn streaming_cost_on_a_long_thread() {
        use std::time::Instant;
        use t3_client::t3_protocol::thread::{TextDelta, TextDeltaTarget};

        let mut detail = long_thread(200);
        let streaming_id = detail.rows.last().unwrap().item.base.id.clone();
        let occurred_at = detail.rows.last().unwrap().item.base.updated_at.clone();
        let expanded = HashSet::new();
        let context = Context {
            expanded: &expanded,
        };
        let mut rows = derive(&detail, &context);
        let mut sigs = signatures(&rows, &detail);
        println!("rows: {} items, {} timeline rows", detail.rows.len(), rows.len());

        let chunk = "streamed words, ";
        let (mut store_time, mut timeline_time) = (Default::default(), Default::default());
        let mut offset = 0u64;
        for n in 0..200u64 {
            let delta = TextDelta {
                sequence: detail.cursor + 1 + n,
                target: TextDeltaTarget::TurnItem,
                id: streaming_id.clone(),
                offset,
                chunk: chunk.into(),
                occurred_at: occurred_at.clone(),
                mirror_item_id: None,
                updated_at: Some(format!("2026-12-12T13:{:02}:{:02}.000Z", n / 60, n % 60)),
                mirror_updated_at: None,
                done: None,
            };
            offset += chunk.len() as u64;
            let started = Instant::now();
            let _change = detail.apply(ThreadStreamItem::TextDelta(delta)).unwrap();
            let applied = Instant::now();
            let next = derive(&detail, &context);
            let next_sigs = signatures(&next, &detail);
            let splice = diff(&sigs, &next_sigs);
            assert!(splice.is_some());
            rows = next;
            sigs = next_sigs;
            store_time += applied - started;
            timeline_time += applied.elapsed();
        }
        let per = |total: std::time::Duration| total.as_secs_f64() * 1e6 / 200.;
        println!(
            "per delta: store {:.1} µs, timeline {:.1} µs (rows {})",
            per(store_time),
            per(timeline_time),
            rows.len()
        );
    }

    #[test]
    fn diff_finds_the_changed_middle() {
        let row = |n: usize| (Row::Entry(n), String::new());
        let old = vec![row(0), row(1), row(2)];
        let mut new = old.clone();
        new[1].1 = "changed".into();
        assert_eq!(diff(&old, &new), Some((1..2, 1)));
        new.push(row(3));
        assert_eq!(diff(&old, &new), Some((1..3, 3)));
        assert_eq!(diff(&old, &old), None);
    }
}
