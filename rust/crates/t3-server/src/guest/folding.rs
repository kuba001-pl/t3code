//! Folding of the completed work of long turns (`planDeferredWorkGroups`, `deferWorkHistoryRows`
//! and `selectTurnFold*` of `threadHistoryPaging.ts` and `turnFoldReplies.ts`): the first item of
//! a long stretch of finished work stands for the rest, with a cursor that loads them.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::{Map, Value, json};

use super::paging::{encode_cursor, id_text};
use crate::orchestration::str_field;
use crate::orchestration::wire::{js_trim, utf16_len};
use crate::provider::acp_adapter::looks_like_interim_narration;

/// `THREAD_HISTORY_INLINE_WORK_ITEM_LIMIT`: a group folds once it is longer than this.
pub const INLINE_LIMIT: usize = 150;

/// `DEFERRED_WORK_ITEM_TYPES`.
const WORK_TYPES: [&str; 6] = [
    "command_execution",
    "reasoning",
    "file_change",
    "file_search",
    "web_search",
    "dynamic_tool",
];

/// `DeferredWorkMode`: `Turn` also folds the replies, subagents and checkpoints between the work.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    Work,
    Turn,
}

/// What decides whether an item folds, beyond the item itself.
#[derive(Clone, Default)]
pub struct Facts {
    pub run_status: Option<String>,
    pub attempt_id: Option<String>,
    pub attempt_status: Option<String>,
    /// The client renders the item's output in place, so its group never folds.
    inline_output: bool,
    has_attachments: bool,
    workflow_subagent: bool,
}

/// The facts of every item of some threads.
#[derive(Clone, Default)]
pub struct FoldFacts {
    items: HashMap<String, Facts>,
    /// Stopped or failed runs, by every item they have, also those the timeline hides.
    blocked: HashSet<String>,
    latest_started: HashMap<String, String>,
}

static NO_FACTS: LazyLock<Facts> = LazyLock::new(Facts::default);

impl FoldFacts {
    /// The facts of every thread a projection's timeline shows items of, of those from `floor` on.
    pub fn of_timeline(
        connection: &Connection,
        projection: &Value,
        floor: i64,
    ) -> rusqlite::Result<Self> {
        let rows = projection["visibleTurnItems"].as_array();
        let threads = rows
            .into_iter()
            .flatten()
            .filter_map(|row| str_field(row, "sourceThreadId"));
        Self::read(connection, threads, floor)
    }

    fn read<'a>(
        connection: &Connection,
        threads: impl IntoIterator<Item = &'a str>,
        floor: i64,
    ) -> rusqlite::Result<Self> {
        let mut facts = Self::default();
        let mut read = HashSet::new();
        for thread in threads {
            if !read.insert(thread) {
                continue;
            }
            let mut statement = connection.prepare_cached(
                "SELECT item.turn_item_id, run.status, attempt.attempt_id, attempt.status,
                   item.inline_work_output,
                   item.type = 'assistant_message' AND (
                     (json_type(item.payload_json, '$.attachments') = 'array'
                       AND json_array_length(item.payload_json, '$.attachments') > 0)
                     OR EXISTS (SELECT 1 FROM orchestration_v2_projection_messages AS message
                       WHERE message.message_id = json_extract(item.payload_json, '$.messageId')
                         AND message.thread_id = item.thread_id
                         AND json_type(message.payload_json, '$.attachments') = 'array'
                         AND json_array_length(message.payload_json, '$.attachments') > 0)),
                   item.type = 'subagent' AND EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_subagents AS subagent
                     WHERE subagent.subagent_id = json_extract(item.payload_json, '$.subagentId')
                       AND subagent.thread_id = item.thread_id
                       AND json_extract(subagent.payload_json, '$.workflow') IS NOT NULL)
                 FROM orchestration_v2_projection_turn_items AS item
                 LEFT JOIN orchestration_v2_projection_runs AS run ON run.run_id = item.run_id
                 LEFT JOIN orchestration_v2_projection_nodes AS node ON node.node_id = item.node_id
                 LEFT JOIN orchestration_v2_projection_run_attempts AS attempt
                   ON attempt.attempt_id = (
                     SELECT attempt_id FROM orchestration_v2_projection_run_attempts
                     WHERE run_id = item.run_id
                       AND root_node_id = COALESCE(node.root_node_id, item.node_id)
                     ORDER BY attempt_ordinal DESC LIMIT 1)
                 WHERE item.thread_id = ?1 AND item.ordinal >= ?2",
            )?;
            let rows = statement.query_map(params![thread, floor], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Facts {
                        run_status: row.get(1)?,
                        attempt_id: row.get(2)?,
                        attempt_status: row.get(3)?,
                        inline_output: row.get(4)?,
                        has_attachments: row.get::<_, Option<bool>>(5)?.unwrap_or(false),
                        workflow_subagent: row.get::<_, Option<bool>>(6)?.unwrap_or(false),
                    },
                ))
            })?;
            for row in rows {
                let (id, item) = row?;
                facts.items.insert(id, item);
            }
            let mut statement = connection.prepare_cached(
                "SELECT DISTINCT run_id FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND run_id IS NOT NULL
                   AND ((type IN ('run_interrupt_request', 'run_interrupt_result')
                       AND status <> 'cancelled')
                     OR (type = 'error' AND status = 'failed' AND parent_item_id IS NULL))",
            )?;
            for run in statement.query_map([thread], |row| row.get(0))? {
                facts.blocked.insert(run?);
            }
            let latest = connection
                .query_row(
                    "SELECT run_id FROM orchestration_v2_projection_runs
                     WHERE thread_id = ?1 AND status <> 'rolled_back'
                       AND json_extract(payload_json, '$.startedAt') IS NOT NULL
                     ORDER BY ordinal DESC LIMIT 1",
                    [thread],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(run) = latest {
                facts.latest_started.insert(thread.to_owned(), run);
            }
        }
        Ok(facts)
    }

    pub fn of(&self, item: &str) -> &Facts {
        self.items.get(item).unwrap_or(&NO_FACTS)
    }

    pub fn is_blocked(&self, run: &str) -> bool {
        self.blocked.contains(run)
    }

    /// `readLatestStartedRunId`.
    pub fn latest_started(&self, thread: &str) -> Option<&str> {
        self.latest_started.get(thread).map(String::as_str)
    }

    /// Undo on a fork's source rolls back a run the fork still shows. It folded while the run
    /// was complete, so opening the fold treats it as complete again.
    pub fn restore_run(&mut self, items: impl Iterator<Item = String>) {
        for id in items {
            if let Some(facts) = self.items.get_mut(&id) {
                facts.run_status = Some("completed".to_owned());
            }
        }
    }
}

/// A timeline row as folding reads it.
#[derive(Clone, Copy)]
pub struct Row<'a> {
    pub thread: &'a str,
    pub id: &'a str,
    pub item: &'a Value,
    pub facts: &'a Facts,
}

impl<'a> Row<'a> {
    /// A row of the visible timeline.
    pub fn visible(row: &'a Value, facts: &'a FoldFacts) -> Self {
        let id = row["sourceItemId"].as_str().unwrap_or_default();
        Self {
            thread: row["sourceThreadId"].as_str().unwrap_or_default(),
            id,
            item: &row["item"],
            facts: facts.of(id),
        }
    }

    fn kind(&self) -> &'a str {
        str_field(self.item, "type").unwrap_or_default()
    }

    pub fn run(&self) -> Option<&'a str> {
        str_field(self.item, "runId")
    }

    fn status(&self) -> &'a str {
        str_field(self.item, "status").unwrap_or_default()
    }

    fn is_superseded(&self) -> bool {
        self.facts.attempt_status.as_deref() == Some("superseded")
    }

    pub fn run_completed(&self) -> bool {
        self.facts.run_status.as_deref() == Some("completed")
    }

    pub fn ordinal(&self) -> i64 {
        self.item["ordinal"].as_i64().unwrap_or(0)
    }

    pub fn is_work_type(&self) -> bool {
        WORK_TYPES.contains(&self.kind())
    }

    /// `isDeferrableWorkItem`.
    pub fn is_deferrable_work(&self) -> bool {
        self.status() == "completed" && !self.facts.inline_output && self.is_work_type()
    }

    /// `isFoldableWorkItem`.
    pub fn is_foldable_work(&self) -> bool {
        self.run().is_some()
            && (self.run_completed() || self.is_superseded())
            && self.is_deferrable_work()
    }

    /// `isFoldableTurnItemCandidate`.
    pub fn is_turn_candidate(&self) -> bool {
        self.run().is_some()
            && self.run_completed()
            && !self.is_superseded()
            && matches!(self.kind(), "assistant_message" | "subagent" | "checkpoint")
    }

    fn text(&self) -> &'a str {
        self.item["text"].as_str().unwrap_or_default()
    }

    /// A reply that settled with nothing to show, or was withdrawn before it said anything.
    fn is_blank_reply(&self) -> bool {
        !self.facts.has_attachments
            && self.item["streaming"] != true
            && js_trim(self.text()).is_empty()
    }

    fn is_withdrawn(&self) -> bool {
        !self.facts.has_attachments && self.status() == "cancelled" && self.text().is_empty()
    }

    /// `blockedTurnFoldRunIds`: a stopped or failed run folds nothing.
    pub fn blocks_run(&self) -> bool {
        match self.kind() {
            "run_interrupt_request" | "run_interrupt_result" => self.status() != "cancelled",
            "error" => self.status() == "failed" && self.item["parentItemId"].is_null(),
            _ => false,
        }
    }

    /// `rowToTurnFoldReplyEntry`.
    fn reply_entry(&self) -> Option<Entry<'a>> {
        match self.kind() {
            "user_message" => matches!(
                str_field(self.item, "inputIntent"),
                Some("steer" | "promoted_queued_to_steer")
            )
            .then_some(Entry::Steer),
            "assistant_message" => (!self.is_withdrawn() && !self.is_blank_reply()).then(|| {
                Entry::Assistant(Reply {
                    id: self.id,
                    text: self.text(),
                    phase: str_field(self.item, "phase"),
                    is_async: self.item["delivery"] == "async",
                })
            }),
            "checkpoint" | "system_notice" | "todo_list" => None,
            "command_execution" if self.item["input"] == "Preparing workspace" => None,
            "user_input_request" => Some(if self.item.get("questionAnswer").is_some() {
                Entry::QuestionAnswer
            } else {
                Entry::InteractivePause
            }),
            "reasoning" => Some(Entry::Reasoning),
            "approval_request" | "secret_request" | "link_request" | "feedback_request"
            | "handoff_request" => Some(Entry::InteractivePause),
            "dynamic_tool" => Some(Entry::Work(str_field(self.item, "toolName"))),
            _ => Some(Entry::Work(None)),
        }
    }
}

#[derive(Clone, Copy)]
struct Reply<'a> {
    id: &'a str,
    text: &'a str,
    phase: Option<&'a str>,
    is_async: bool,
}

/// `TurnFoldReplyEntry`.
#[derive(Clone, Copy)]
enum Entry<'a> {
    Assistant(Reply<'a>),
    Steer,
    QuestionAnswer,
    InteractivePause,
    Reasoning,
    /// The name of a dynamic tool, if it was one.
    Work(Option<&'a str>),
}

impl Entry<'_> {
    fn is_async(&self) -> bool {
        matches!(self, Self::Assistant(reply) if reply.is_async)
    }

    fn uses(&self, tools: &Regex) -> bool {
        matches!(self, Self::Work(Some(tool)) if tools.is_match(tool))
    }
}

/// JavaScript's `\s`, and its complement.
const SPACE: &str = r"[\t\n\x0B\x0C\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]";
const INK: &str = r"[^\t\n\x0B\x0C\r \u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]";

#[allow(clippy::expect_used)]
fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a constant pattern")
}

static RICH_STRUCTURE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&format!(
        r"(?m)(?:^\#{{1,6}}{SPACE}+{INK}|^```|^\|.+\|{SPACE}*$)"
    ))
});
static LIST_ITEM: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"(?m)^{SPACE}*(?:[-*+]|[0-9]+\.){SPACE}+{INK}")));
static QUESTION_TOOL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)(?:^|[._:/-])(?:askuserquestion|ask_question)$"));
static PAUSE_TOOL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)(?:^|[._:/-])(?:askuserquestion|ask_question|request_secret)$"));
/// Tools an agent calls to wait or tidy up after it has already answered.
static HOUSEKEEPING_TOOL: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)(?:^|[._:/-])(?:watch_pull_request|unwatch_pull_request|link_pull_requests?|link_issue|t3_background_wait|taskstop|manage_task|t3_preview_close|preview_close|device_close|t3_thread_organize)$",
    )
});
const MAX_HOUSEKEEPING_TOOLS: usize = 4;
const MIN_ANSWER_LENGTH: usize = 180;

/// The text with JavaScript's other line ends as `\n`, which is all `(?m)` knows here.
fn lines(text: &str) -> String {
    text.replace(['\r', '\u{2028}', '\u{2029}'], "\n")
}

/// `isShortInterimNarration`.
fn is_short_narration(text: &str) -> bool {
    utf16_len(text) < 320
        && !text.contains("\n\n")
        && !RICH_STRUCTURE.is_match(&lines(text))
        && !LIST_ITEM.is_match(&lines(text))
        && looks_like_interim_narration(text)
}

/// `isThinReply`: a short sign-off with no headings, code, tables, or real list.
fn is_thin_reply(text: &str) -> bool {
    utf16_len(text) <= 260
        && !RICH_STRUCTURE.is_match(&lines(text))
        && LIST_ITEM.find_iter(&lines(text)).count() < 2
}

/// `findTerminalTurnFoldAssistantIndex`.
fn terminal_index(entries: &[Entry]) -> Option<usize> {
    entries
        .iter()
        .rposition(|entry| matches!(entry, Entry::Assistant(reply) if !reply.is_async))
}

/// `selectTurnFoldSteerAnswerIds`, with the reply that confirmed each answer.
fn steer_answers<'a>(entries: &[Entry<'a>], ids: &mut HashSet<&'a str>) {
    let mut awaiting = false;
    let mut candidate: Option<&str> = None;
    for entry in entries {
        if matches!(entry, Entry::Reasoning) || entry.is_async() {
            continue;
        }
        let reply = match entry {
            Entry::Assistant(reply) => Some(reply.id),
            _ => None,
        };
        if let (Some(answer), Some(reply)) = (candidate, reply) {
            ids.extend([answer, reply]);
        }
        candidate = None;
        if matches!(entry, Entry::Steer) {
            awaiting = true;
        } else if reply.is_some() && awaiting {
            candidate = reply;
            awaiting = false;
        }
    }
}

/// `replyBefore`: the reply reached by walking back past reasoning and whatever `skip` accepts.
fn reply_before<'a>(
    entries: &[Entry<'a>],
    mut skip: impl FnMut(&Entry<'a>) -> bool,
) -> Option<Reply<'a>> {
    for entry in entries.iter().rev() {
        if matches!(entry, Entry::Reasoning) || skip(entry) {
            continue;
        }
        return match entry {
            Entry::Assistant(reply) => Some(*reply),
            _ => None,
        };
    }
    None
}

/// `selectRetainedTurnFoldAssistantIds`.
fn retained_replies<'a>(entries: &[Entry<'a>], retained: &mut HashSet<&'a str>) {
    for (index, entry) in entries.iter().enumerate() {
        match entry {
            Entry::Assistant(reply) if reply.is_async => {
                retained.insert(reply.id);
            }
            Entry::QuestionAnswer => {
                let reply = reply_before(&entries[..index], |skipped| {
                    skipped.is_async() || skipped.uses(&QUESTION_TOOL)
                });
                if let Some(reply) = reply
                    && reply.phase != Some("commentary")
                {
                    retained.insert(reply.id);
                }
            }
            Entry::Steer => {
                let mut crossed_pause = false;
                let reply = reply_before(&entries[..index], |skipped| {
                    if skipped.is_async() {
                        return true;
                    }
                    let pause = matches!(skipped, Entry::InteractivePause | Entry::QuestionAnswer)
                        || skipped.uses(&PAUSE_TOOL);
                    crossed_pause |= pause;
                    pause
                });
                if let Some(reply) = reply
                    && reply.phase != Some("commentary")
                {
                    let text = js_trim(reply.text);
                    if crossed_pause || (utf16_len(text) >= 120 && !is_short_narration(text)) {
                        retained.insert(reply.id);
                    }
                }
            }
            _ => {}
        }
    }
    let Some(index) = terminal_index(entries) else {
        return;
    };
    let Entry::Assistant(terminal) = entries[index] else {
        return;
    };
    let closing = js_trim(terminal.text);
    if !is_thin_reply(closing) {
        return;
    }
    let mut housekeeping = 0;
    let reply = reply_before(&entries[..index], |skipped| {
        if let Entry::Assistant(reply) = skipped {
            return reply.is_async || utf16_len(js_trim(reply.text)) < MIN_ANSWER_LENGTH;
        }
        if !skipped.uses(&HOUSEKEEPING_TOOL) {
            return false;
        }
        housekeeping += 1;
        housekeeping <= MAX_HOUSEKEEPING_TOOLS
    });
    if let Some(reply) = reply
        && reply.phase.is_none()
    {
        let text = js_trim(reply.text);
        if utf16_len(text) * 2 >= utf16_len(closing) * 3 && !is_short_narration(text) {
            retained.insert(reply.id);
        }
    }
}

/// `CompletedRunTurnFoldInfo`: which rows of a completed run stay in a folded turn.
struct RunInfo<'a> {
    /// Rows from this one on, counted within the run, stay: the closing reply and what follows.
    terminal: usize,
    has_terminal: bool,
    is_streaming: bool,
    has_live_subagent: bool,
    retained: HashSet<&'a str>,
}

fn is_terminal_subagent(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted")
}

fn run_info<'a>(rows: &[Row<'a>]) -> RunInfo<'a> {
    let mut entries = Vec::new();
    let mut entry_rows = Vec::new();
    let mut retained = HashSet::new();
    let (mut is_streaming, mut has_live_subagent, mut has_async) = (false, false, false);
    let mut blank_fallback = None;
    for (index, row) in rows.iter().enumerate() {
        match row.kind() {
            "assistant_message" => {
                is_streaming |= row.item["streaming"] == true;
                if row.item["phase"] == "final_answer" {
                    retained.insert(row.id);
                }
                if !row.is_withdrawn() {
                    if row.item["delivery"] == "async" {
                        has_async |= !row.is_blank_reply();
                    } else {
                        blank_fallback = Some(index);
                    }
                }
            }
            "subagent" => has_live_subagent |= !is_terminal_subagent(row.status()),
            _ => {}
        }
        if let Some(entry) = row.reply_entry() {
            entries.push(entry);
            entry_rows.push(index);
        }
    }
    let terminal = terminal_index(&entries)
        .map(|index| entry_rows[index])
        .or(blank_fallback.filter(|_| !has_async));
    retained_replies(&entries, &mut retained);
    if let Some(index) = terminal {
        retained.insert(rows[index].id);
    }
    steer_answers(&entries, &mut retained);
    RunInfo {
        terminal: terminal.unwrap_or(rows.len()),
        has_terminal: terminal.is_some(),
        is_streaming,
        has_live_subagent,
        retained,
    }
}

/// Which subagents fold with their turn.
#[derive(Clone, Copy)]
pub enum Subagents<'a> {
    /// Finished ones, except in the thread's latest run.
    Settled {
        latest_run: Option<&'a str>,
    },
    /// As the cursor being opened was issued.
    Include,
    Exclude,
}

/// `DeferredWorkGroup`, as places in the planned rows.
pub struct Group {
    /// The first stays in the timeline and stands for the rest.
    pub rows: Vec<usize>,
    pub deferred_turn: bool,
    pub deferred_subagents: bool,
}

/// `planDeferredWorkGroups`. `only_run` limits turn folding to one run, by thread and run.
pub fn plan(
    rows: &[Row],
    fold: Fold,
    inline_limit: usize,
    subagents: Subagents,
    only_run: Option<(&str, &str)>,
) -> Vec<Group> {
    let blocked: HashSet<&str> = rows
        .iter()
        .filter(|row| row.blocks_run())
        .filter_map(Row::run)
        .collect();
    let mut runs: HashMap<(&str, &str), Vec<Row>> = HashMap::new();
    if fold == Fold::Turn {
        for row in rows {
            if let Some(run) = row.run()
                && row.run_completed()
                && !blocked.contains(run)
                && only_run.is_none_or(|only| only == (row.thread, run))
            {
                runs.entry((row.thread, run)).or_default().push(*row);
            }
        }
    }
    let runs: HashMap<(&str, &str), RunInfo> = runs
        .into_iter()
        .map(|(key, rows)| (key, run_info(&rows)))
        .collect();
    let mut places: HashMap<(&str, &str), usize> = HashMap::new();
    let mut segments: HashMap<(&str, &str), usize> = HashMap::new();
    let mut groups: indexmap::IndexMap<(&str, &str, usize, &str), Vec<usize>> =
        indexmap::IndexMap::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(run) = row.run() else { continue };
        let key = (row.thread, run);
        if row.kind() == "user_message" {
            *segments.entry(key).or_default() += 1;
        }
        if blocked.contains(run) {
            continue;
        }
        let info = runs.get(&key).filter(|_| row.run_completed());
        let place = info.map(|_| {
            let next = places.entry(key).or_default();
            *next += 1;
            *next - 1
        });
        let mut eligible = row.is_foldable_work();
        if !eligible
            && !row.is_superseded()
            && let (Some(info), Some(place)) = (info, place)
            && !info.is_streaming
            && place < info.terminal
        {
            eligible = match row.kind() {
                "assistant_message" => {
                    row.status() == "completed"
                        && row.item["streaming"] != true
                        && row.item["delivery"] != "async"
                        && !row.facts.has_attachments
                        && !info.retained.contains(row.id)
                }
                "subagent" => {
                    !row.facts.workflow_subagent
                        && match subagents {
                            Subagents::Exclude => false,
                            Subagents::Include => true,
                            Subagents::Settled { latest_run } => {
                                !info.has_live_subagent
                                    && is_terminal_subagent(row.status())
                                    && latest_run != Some(run)
                            }
                        }
                }
                "checkpoint" => info.has_terminal,
                _ => false,
            };
        }
        if eligible {
            let segment = segments.get(&key).copied().unwrap_or(0);
            let attempt = row.facts.attempt_id.as_deref().unwrap_or_default();
            groups
                .entry((row.thread, run, segment, attempt))
                .or_default()
                .push(index);
        }
    }
    groups
        .into_values()
        .filter_map(|mut group| {
            // Clients look for folded work on a work item, and place what it stands for after it.
            let anchor = group
                .iter()
                .position(|index| rows[*index].is_foldable_work())?;
            group.drain(..anchor);
            let is_turn = fold == Fold::Turn;
            (group.len() > inline_limit).then(|| Group {
                deferred_turn: is_turn && group.iter().any(|i| !rows[*i].is_deferrable_work()),
                deferred_subagents: is_turn && group.iter().any(|i| rows[*i].kind() == "subagent"),
                rows: group,
            })
        })
        .collect()
}

/// The `deferredWork` of a group's first item: `rows` are the group's rows, `omitted` whether a
/// row after the first left the timeline.
pub fn deferred_work(
    rows: &[Row],
    deferred_turn: bool,
    deferred_subagents: bool,
    omitted: impl Fn(&Row) -> bool,
) -> Value {
    let last = &rows[rows.len() - 1];
    let content = deferred_turn
        && rows[1..]
            .iter()
            .any(|row| matches!(row.kind(), "assistant_message" | "subagent") && omitted(row));
    let mut work = Map::new();
    work.insert(
        "cursor".into(),
        json!(encode_cursor(
            0,
            last.thread,
            last.id,
            last.ordinal(),
            None,
            true,
            deferred_turn.then_some(Some(deferred_subagents)),
        )),
    );
    work.insert("itemCount".into(), json!(rows.len()));
    work.insert("lastOrdinal".into(), json!(last.ordinal()));
    if content {
        work.insert("deferredTurn".into(), json!(true));
    }
    Value::Object(work)
}

/// An item standing for the work folded behind it.
pub fn with_deferred_work(item: &mut Value, work: Value) {
    if let Some(item) = item.as_object_mut() {
        item.shift_insert(0, "deferredWork".into(), work);
    }
}

/// `deferWorkHistoryRows`: the timeline without its folded rows, still counted by their places in
/// the whole. The row of `retain` stays wherever it is.
pub fn defer_rows(
    timeline: &[Value],
    facts: &FoldFacts,
    fold: Fold,
    inline_limit: usize,
    retain: Option<&str>,
    latest_run: Option<&str>,
) -> Vec<Value> {
    let rows: Vec<Row> = timeline
        .iter()
        .map(|row| Row::visible(row, facts))
        .collect();
    let is_retained = |row: &Row| {
        retain.is_some_and(|entry| {
            row.id == entry || row.item.get("messageId").map(id_text).as_deref() == Some(entry)
        })
    };
    let mut omitted: HashSet<usize> = HashSet::new();
    let mut anchors: HashMap<usize, Value> = HashMap::new();
    for group in plan(
        &rows,
        fold,
        inline_limit,
        Subagents::Settled { latest_run },
        None,
    ) {
        let members: Vec<Row> = group.rows.iter().map(|index| rows[*index]).collect();
        omitted.extend(
            group.rows[1..]
                .iter()
                .filter(|index| !is_retained(&rows[**index])),
        );
        anchors.insert(
            group.rows[0],
            deferred_work(
                &members,
                group.deferred_turn,
                group.deferred_subagents,
                |row| !is_retained(row),
            ),
        );
    }
    timeline
        .iter()
        .enumerate()
        .filter(|(index, _)| !omitted.contains(index))
        .map(|(index, row)| {
            let mut row = row.clone();
            if let Some(work) = anchors.remove(&index) {
                with_deferred_work(&mut row["item"], work);
            }
            row
        })
        .collect()
}
