//! Turns a thread's visible turn items into timeline rows the way the web app does
//! (`apps/web/src/session-logic.ts`, `components/chat/MessagesTimeline.logic.ts`,
//! `client-runtime/src/work-log/presentation.ts`): work entries of one run group under a
//! summary, a finished run folds behind "Worked for …", and the live run shows "Working for …".
//!
//! Pure and cheap: rows hold indexes into `ThreadDetail::rows`, so re-deriving clones no text.
//! [`Timeline`] re-derives only from the run an update touched (a streamed token re-derives the
//! live run, not the thread) and [`diff`] turns that into one list splice.

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use serde_json::Value;
use t3_client::store::{ThreadDetail, item_request_id};
use t3_client::t3_protocol::common::RunStatus;
use t3_client::t3_protocol::thread::{ItemStatus, TurnItem, TurnItemBody};

use crate::time;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
            "todo_list" | "error" | "system_notice" | "notification" | "handoff" | "fork"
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

/// Every row at once; the app keeps a [`Timeline`] instead.
#[cfg(test)]
pub fn derive(detail: &ThreadDetail, context: &Context<'_>) -> Vec<Row> {
    let mut timeline = Timeline::default();
    timeline.update(detail, context, None);
    timeline.rows
}

/// The end of the stretch of rows that starts at `start` and shares its run id.
fn segment_end(detail: &ThreadDetail, start: usize) -> usize {
    let run = &detail.rows[start].item.base.run_id;
    detail.rows[start..]
        .iter()
        .position(|row| &row.item.base.run_id != run)
        .map_or(detail.rows.len(), |len| start + len)
}

/// One run's rows (`range` is a maximal stretch of `detail.rows` with one run id), appended to
/// `out`. Runs derive independently, so an update re-derives only the runs it touched.
fn derive_segment(
    detail: &ThreadDetail,
    context: &Context<'_>,
    range: Range<usize>,
    live_run: Option<&str>,
    out: &mut Vec<Row>,
) {
    let mut seg: Vec<Row> = Vec::new();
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

    // A run that ended gets a fold right after its prompt; record where the prompt sits.
    let run = detail.rows[range.start].item.base.run_id.clone();
    let live = run.is_some() && run.as_deref() == live_run;
    let mut fold_at: Option<(usize, String)> = None;
    for ix in range {
        let item = &detail.rows[ix].item;
        match &item.body {
            // The answer to a question folds into the question's row.
            TurnItemBody::UserMessage { message_id, .. }
                if message_id.starts_with("async-answer:") => {}
            TurnItemBody::UserInputRequest { extra, .. }
                if extra.contains_key("questionAnswer") =>
            {
                flush(&mut seg, &mut group, &group_run, &mut group_approved);
                seg.push(Row::Answered(ix));
            }
            TurnItemBody::UserMessage { .. } => {
                flush(&mut seg, &mut group, &group_run, &mut group_approved);
                seg.push(Row::User(ix));
                if let Some(run_id) = &run
                    && live
                {
                    // The live run is among the newest.
                    let started_at = detail
                        .runs
                        .iter()
                        .rev()
                        .find(|candidate| &candidate.id == run_id)
                        .and_then(|candidate| {
                            candidate
                                .started_at
                                .clone()
                                .or_else(|| Some(candidate.requested_at.clone()))
                        });
                    seg.push(Row::Working { started_at });
                } else if let Some(run_id) = &run {
                    fold_at = Some((seg.len(), run_id.clone()));
                }
            }
            TurnItemBody::AssistantMessage { .. } => {
                flush(&mut seg, &mut group, &group_run, &mut group_approved);
                seg.push(Row::Assistant(ix));
                last_reply = Some(ix);
            }
            _ if item.body.type_name() == "run_interrupt_result" => {
                flush(&mut seg, &mut group, &group_run, &mut group_approved);
                seg.push(Row::Interrupted(ix));
            }
            _ if !is_work(item) => {}
            _ if is_standalone(item, detail) => {
                flush(&mut seg, &mut group, &group_run, &mut group_approved);
                seg.push(match &item.body {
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
    flush(&mut seg, &mut group, &group_run, &mut group_approved);
    push_meta(&mut seg, last_reply.take(), run.as_deref() == live_run);
    let folds: Vec<(usize, String, usize)> = fold_at
        .into_iter()
        .map(|(at, run_id)| (at, run_id, seg.len()))
        .collect();
    out.extend(apply_folds(seg, folds, detail, context));
}

/// The brain row while the live run has nothing else to show (`last` is the row before it).
fn thinking_row(detail: &ThreadDetail, last: Option<&Row>, live_run: Option<&str>) -> bool {
    let Some(live_run) = live_run else {
        return false;
    };
    let has_live_activity =
        last.is_some_and(|row| !matches!(row, Row::User(_) | Row::Working { .. }));
    if has_live_activity || detail.pending_cards().next().is_some() {
        return false;
    }
    // The live run is the newest, so its rows sit after every other run's prompt.
    let live_rows = detail
        .rows
        .iter()
        .rev()
        .take_while(|row| {
            row.item.base.run_id.as_deref() == Some(live_run)
                || !matches!(row.item.body, TurnItemBody::UserMessage { .. })
        })
        .any(|row| row.item.base.run_id.as_deref() == Some(live_run) && is_work(&row.item));
    !live_rows
}

/// The derived rows, kept so an update re-derives only from the run it touched and splices just
/// the rows whose look changed.
#[derive(Debug, Default)]
pub struct Timeline {
    pub rows: Vec<Row>,
    /// A hash of each row and the versions of the items it shows (see [`signature`]).
    signatures: Vec<u64>,
    /// `(detail row, timeline row)` where each run's rows start.
    starts: Vec<(usize, usize)>,
}

impl Timeline {
    /// Re-derives from the run holding detail row `from - 1` (everything when `None`), and returns
    /// the list splice: rows `old` (before) became `new_len` rows.
    pub fn update(
        &mut self,
        detail: &ThreadDetail,
        context: &Context<'_>,
        from: Option<usize>,
    ) -> Option<(Range<usize>, usize)> {
        // Rows before `from` are unchanged, so every run that starts before the one holding
        // `from - 1` derives the same rows; a row at `from` may join that run.
        let keep = match from {
            Some(from) if from > 0 => self
                .starts
                .iter()
                .rposition(|&(start, _)| start < from)
                .unwrap_or(0),
            _ => 0,
        };
        let (detail_start, row_start) = self.starts.get(keep).copied().unwrap_or((0, 0));
        self.starts.truncate(keep);
        self.rows.truncate(row_start);
        let old = self
            .signatures
            .split_off(row_start.min(self.signatures.len()));

        let live_run = detail.activity_run().map(|run| run.id.as_str());
        let mut start = detail_start.min(detail.rows.len());
        while start < detail.rows.len() {
            let end = segment_end(detail, start);
            self.starts.push((start, self.rows.len()));
            derive_segment(detail, context, start..end, live_run, &mut self.rows);
            start = end;
        }
        if thinking_row(detail, self.rows.last(), live_run) {
            self.rows.push(Row::Thinking);
        }
        self.signatures.extend(
            self.rows[row_start..]
                .iter()
                .map(|row| signature(row, detail)),
        );
        diff(&old, &self.signatures[row_start..])
            .map(|(range, new_len)| (range.start + row_start..range.end + row_start, new_len))
    }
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
        .activity_run()
        .is_some_and(|run| item.base.run_id.as_deref() == Some(run.id.as_str()))
}

/// A row's identity plus what changes its look (its items' versions and pending state).
fn signature(row: &Row, detail: &ThreadDetail) -> u64 {
    let mut hasher = DefaultHasher::new();
    row.hash(&mut hasher);
    let mut item = |ix: usize| {
        let item = &detail.rows[ix].item;
        detail.item_version(&item.base.id).hash(&mut hasher);
        item_request_id(item)
            .is_some_and(|id| detail.is_pending(id))
            .hash(&mut hasher);
    };
    match row {
        Row::User(ix)
        | Row::Assistant(ix)
        | Row::Entry(ix)
        | Row::Approval(ix)
        | Row::Interrupted(ix)
        | Row::Answered(ix)
        | Row::Meta(ix)
        | Row::Summarized { entry: ix, .. } => item(*ix),
        Row::Group { entries, .. } => entries.iter().for_each(|ix| item(*ix)),
        Row::Working { .. } | Row::Fold { .. } | Row::Thinking => {}
    }
    hasher.finish()
}

/// The smallest splice that turns `old` into `new`.
pub fn diff<T: PartialEq>(old: &[T], new: &[T]) -> Option<(Range<usize>, usize)> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use t3_client::store::RowsChange;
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

    /// A text delta on the streaming reply (the last row), as the server sends it.
    fn delta(detail: &ThreadDetail, offset: u64, chunk: &str) -> ThreadStreamItem {
        let last = &detail.rows.last().unwrap().item;
        ThreadStreamItem::TextDelta(t3_client::t3_protocol::thread::TextDelta {
            sequence: detail.cursor + 1,
            target: t3_client::t3_protocol::thread::TextDeltaTarget::TurnItem,
            id: last.base.id.clone(),
            offset,
            chunk: chunk.into(),
            occurred_at: last.base.updated_at.clone(),
            mirror_item_id: None,
            updated_at: None,
            mirror_updated_at: None,
            done: None,
        })
    }

    /// Streaming cost over a long thread: store apply plus the timeline update, per delta. It
    /// should not grow with the thread.
    /// `cargo test -p t3-desktop --bin t3-desktop streaming_cost -- --ignored --nocapture`
    #[test]
    #[ignore = "timing measurement, run by hand"]
    fn streaming_cost_on_a_long_thread() {
        use std::time::{Duration, Instant};

        let expanded = HashSet::new();
        let context = Context {
            expanded: &expanded,
        };
        for runs in [200, 2000] {
            let mut detail = long_thread(runs);
            let mut timeline = Timeline::default();
            timeline.update(&detail, &context, None);
            let chunk = "streamed words, ";
            let (mut store_time, mut timeline_time) = (Duration::ZERO, Duration::ZERO);
            for n in 0..200u64 {
                let delta = delta(&detail, n * chunk.len() as u64, chunk);
                let started = Instant::now();
                let change = detail.apply(delta).unwrap();
                let applied = Instant::now();
                let RowsChange::Splice { old, .. } = change.rows else {
                    panic!("a delta splices its row")
                };
                let splice = timeline.update(&detail, &context, Some(old.start));
                assert_eq!(
                    splice.map(|(old, new_len)| (old.len(), new_len)),
                    Some((1, 1))
                );
                store_time += applied - started;
                timeline_time += applied.elapsed();
            }
            let per = |total: Duration| total.as_secs_f64() * 1e6 / 200.;
            println!(
                "{} items, {} timeline rows: per delta store {:.1} µs, timeline {:.1} µs",
                detail.rows.len(),
                timeline.rows.len(),
                per(store_time),
                per(timeline_time),
            );
            assert_eq!(timeline.rows, derive(&detail, &context));
        }
    }

    #[test]
    fn an_update_re_derives_only_the_live_run() {
        let expanded = HashSet::new();
        let context = Context {
            expanded: &expanded,
        };
        let mut detail = long_thread(4);
        let mut timeline = Timeline::default();
        timeline.update(&detail, &context, None);
        assert_eq!(timeline.rows, derive(&detail, &context));
        let before = timeline.rows.clone();

        // A streamed token redraws one row.
        let change = detail.apply(delta(&detail, 0, "Hi")).unwrap();
        let RowsChange::Splice { old, .. } = change.rows else {
            panic!("a delta splices its row")
        };
        let (range, new_len) = timeline
            .update(&detail, &context, Some(old.start))
            .expect("the streamed row changed");
        assert_eq!((range.len(), new_len), (1, 1));
        assert_eq!(timeline.rows, before, "same rows, one redrawn");

        // A new work item in the live run lands where a full derivation puts it.
        let mut item = serde_json::to_value(&detail.rows[3].item).unwrap();
        item["id"] = "turn-item:new-command".into();
        item["ordinal"] = (detail.rows.last().unwrap().item.base.ordinal + 1).into();
        let event: ThreadStreamItem = serde_json::from_value(serde_json::json!({
            "kind": "event",
            "sequence": detail.cursor + 1,
            "event": {
                "id": "event:new-command",
                "threadId": detail.thread.id,
                "occurredAt": "2026-12-12T13:00:00.000Z",
                "type": "turn-item.updated",
                "payload": item,
            },
        }))
        .unwrap();
        let change = detail.apply(event).unwrap();
        let RowsChange::Splice { old, .. } = change.rows else {
            panic!("a new item splices")
        };
        assert!(
            timeline
                .update(&detail, &context, Some(old.start))
                .is_some()
        );
        assert_eq!(timeline.rows, derive(&detail, &context));
    }

    #[test]
    fn diff_finds_the_changed_middle() {
        let old = vec![0u64, 1, 2];
        let mut new = old.clone();
        new[1] = 7;
        assert_eq!(diff(&old, &new), Some((1..2, 1)));
        new.push(3);
        assert_eq!(diff(&old, &new), Some((1..3, 3)));
        assert_eq!(diff(&old, &old), None);
    }
}
