//! Guest history windows (`orchestration-v2/threadHistoryPaging.ts`): the bounded opening snapshot
//! (`buildBoundedThreadProjection`) and older pages from its cursor (`getThreadHistoryPage` with no
//! work mode), computed over the thread's full visible timeline.
//!
//! Node reads the opening snapshot through a SQL window (`getThreadSnapshotWindow`) before
//! bounding it; `snapshot_window` keeps the same records of the whole projection. The owner's
//! subscription and its HTTP routes page with the same code.

use std::collections::{BTreeSet, HashMap, HashSet};

use base64::Engine;
use serde_json::{Map, Value, json};

use super::folding::{self, Fold, FoldFacts, INLINE_LIMIT, Row, Subagents};
use crate::host::assets::signer::BASE64URL;
use crate::orchestration::str_field;
use crate::orchestration::thread::{Bodies, sort_messages};

const MAX_RAW_TURNS: usize = 150;
const CURSOR_MAX_LENGTH: usize = 4_096;
/// The rows of a window whose newest turn fits a page (`THREAD_HISTORY_TURN_SNAPSHOT_ROW_LIMIT`).
const TURN_SNAPSHOT_ROWS: usize = 502;

/// How much of a thread `snapshot_window` keeps.
#[derive(Clone, Copy)]
pub struct Window {
    /// Rows kept when the newest turn does not fit a page.
    rows: usize,
    user_turns: usize,
    /// `pruneOffWindowMessages`: messages no kept record needs are left out.
    pub prune_messages: bool,
}

impl Window {
    /// A guest's or a linked server's stream.
    pub const SHARED: Self = Self {
        rows: 600,
        user_turns: 20,
        prune_messages: false,
    };
    /// The owner's subscription and bounded snapshot.
    pub const fn owner(prune_messages: bool) -> Self {
        Self {
            rows: 77,
            user_turns: 10,
            prune_messages,
        }
    }
}

/// `ThreadHistoryPagePolicy`.
#[derive(Clone, Copy)]
struct Policy {
    max_user_turns: Option<usize>,
    max_items: usize,
    max_turn_items: Option<usize>,
    max_raw_turns: Option<usize>,
    max_encoded_bytes: f64,
    trim_unmatched_turn: bool,
}

/// `THREAD_HISTORY_PAGE_POLICY`.
const PAGE_POLICY: Policy = Policy {
    max_user_turns: Some(10),
    max_items: 75,
    max_turn_items: Some(500),
    max_raw_turns: None,
    max_encoded_bytes: 1_048_576.0,
    trim_unmatched_turn: true,
};

/// `OLDER_THREAD_HISTORY_PAGE_POLICY`.
const OLDER_POLICY: Policy = Policy {
    max_user_turns: Some(40),
    max_items: 150,
    max_turn_items: Some(1_000),
    max_raw_turns: Some(300),
    max_encoded_bytes: 2.0 * 1_048_576.0,
    trim_unmatched_turn: false,
};

/// `THREAD_HISTORY_JUMP_PAGE_POLICY`: bounded by size alone, as the client shows none of the
/// rows on the way to an entry until it arrives.
const JUMP_POLICY: Policy = Policy {
    max_user_turns: None,
    max_items: 4_000,
    max_turn_items: None,
    max_raw_turns: Some(usize::MAX),
    max_encoded_bytes: 8.0 * 1_048_576.0,
    trim_unmatched_turn: false,
};

const PAGE_POLICY_TURNS: usize = 10;
const DETACH_MIN_ROWS: usize = 1_000;
const DETACHED_LEAD_ROWS: usize = 350;
const DETACHED_TRAILING_ROWS: usize = 30;
const DETACHED_USER_TURNS: usize = 20;
const DETACHED_LEAD_TURNS: usize = DETACHED_USER_TURNS - 3;

/// `ThreadHistoryPrefix`.
#[derive(Default)]
struct Prefix {
    has_user_turn: bool,
    has_human_user_message: bool,
    started_runs: HashSet<String>,
}

struct Page {
    items: Vec<Value>,
    next_cursor: Option<String>,
    has_more_history: bool,
    has_earlier_user_message: bool,
}

/// The length of `value` as JSON.
fn bytes_of(value: &Value) -> f64 {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    if serde_json::to_writer(&mut count, value).is_err() {
        return 0.0;
    }
    #[allow(clippy::cast_precision_loss)]
    let bytes = count.0 as f64;
    bytes
}

fn run_id(item: &Value) -> Option<&str> {
    str_field(item, "runId")
}

fn is_turn_start(item: &Value) -> bool {
    str_field(item, "type") == Some("user_message")
        && matches!(
            str_field(item, "inputIntent"),
            Some("turn_start" | "queued_turn")
        )
}

/// `isThreadHistoryUserTurn`.
fn is_user_turn(item: &Value) -> bool {
    is_turn_start(item) && str_field(item, "createdBy") == Some("user")
}

/// `isThreadHistoryHumanUserMessage`.
fn is_human_user_message(item: &Value) -> bool {
    str_field(item, "type") == Some("user_message") && str_field(item, "createdBy") == Some("user")
}

/// `threadHistoryTurnStarts`.
fn turn_starts(rows: &[Value], earlier: Option<&HashSet<String>>) -> Vec<bool> {
    let mut started: HashSet<String> = earlier.cloned().unwrap_or_default();
    rows.iter()
        .map(|row| {
            let item = &row["item"];
            let kind = str_field(item, "type");
            if kind != Some("user_message") && kind != Some("notification") {
                return false;
            }
            let first_input = run_id(item).is_some_and(|run| !started.contains(run));
            if let Some(run) = run_id(item) {
                started.insert(run.to_owned());
            }
            if kind == Some("notification") {
                first_input
            } else {
                is_turn_start(item)
            }
        })
        .collect()
}

fn same_source(left: &Value, right: &Value) -> bool {
    left["sourceThreadId"] == right["sourceThreadId"]
        && left["sourceItemId"] == right["sourceItemId"]
}

fn position_of(row: &Value) -> i64 {
    row["position"].as_i64().unwrap_or(0)
}

fn renumber(rows: Vec<Value>) -> Vec<Value> {
    rows.into_iter()
        .enumerate()
        .map(|(position, mut row)| {
            if row["position"].as_u64() != Some(position as u64) {
                row["position"] = json!(position);
            }
            row
        })
        .collect()
}

/// `encodeThreadHistoryCursor`, keys in Node's order. `turn` marks a cursor into folded turn
/// rows, and says whether subagents were among them.
pub fn encode_cursor(
    sequence: i64,
    thread: &str,
    item: &str,
    position: i64,
    ordinal: Option<i64>,
    inclusive: bool,
    turn: Option<Option<bool>>,
) -> String {
    let string = |text: &str| serde_json::to_string(text).unwrap_or_default();
    let mut payload = format!(
        "{{\"v\":1,\"seq\":{sequence},\"st\":{},\"si\":{},\"p\":{position}",
        string(thread),
        string(item),
    );
    if let Some(ordinal) = ordinal {
        payload.push_str(&format!(",\"o\":{ordinal}"));
    }
    if inclusive {
        payload.push_str(",\"inclusive\":true");
    }
    if let Some(subagents) = turn {
        payload.push_str(",\"dt\":true");
        if let Some(subagents) = subagents {
            payload.push_str(&format!(",\"ds\":{subagents}"));
        }
    }
    payload.push('}');
    BASE64URL.encode(payload)
}

/// `ThreadHistoryCursorPayload`.
pub struct Cursor {
    st: String,
    si: String,
    p: i64,
    o: Option<i64>,
    inclusive: bool,
    /// The cursor opens a folded turn (`dt`); whether its subagents were folded too (`ds`).
    turn: Option<bool>,
}

fn non_negative_int(value: &Value) -> Option<i64> {
    let number = value.as_f64()?;
    #[allow(clippy::cast_possible_truncation)]
    (number >= 0.0 && number.fract() == 0.0 && number <= 9_007_199_254_740_991.0)
        .then_some(number as i64)
}

/// `decodeThreadHistoryCursor`: `None` for a cursor Node calls invalid.
pub fn decode_cursor(cursor: &str) -> Option<Cursor> {
    if cursor.is_empty() || cursor.len() > CURSOR_MAX_LENGTH {
        return None;
    }
    // Node's base64url decoder skips characters outside the alphabet and padding.
    let cleaned: String = cursor
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    // A lone trailing character carries no whole byte.
    let usable = cleaned.len() - usize::from(cleaned.len() % 4 == 1);
    let bytes = BASE64URL.decode(&cleaned[..usable]).ok()?;
    let payload: Value = serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()?;
    let object = payload.as_object()?;
    (object.get("v")? == &json!(1)).then_some(())?;
    non_negative_int(object.get("seq")?)?;
    let text = |key: &str| {
        object
            .get(key)?
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let optional_bool = |key: &str| match object.get(key) {
        None => Some(false),
        Some(Value::Bool(value)) => Some(*value),
        Some(_) => None,
    };
    let o = match object.get("o") {
        None => None,
        Some(value) => Some(non_negative_int(value)?),
    };
    let is_turn = optional_bool("dt")?;
    let subagents = optional_bool("ds")? || !object.contains_key("ds");
    Some(Cursor {
        st: text("st")?,
        si: text("si")?,
        p: non_negative_int(object.get("p")?)?,
        o,
        inclusive: optional_bool("inclusive")?,
        turn: is_turn.then_some(subagents),
    })
}

pub fn id_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `findCursorEndIndex`.
fn cursor_end_index(rows: &[Value], cursor: &Cursor) -> usize {
    if let Some(index) = rows.iter().position(|row| {
        id_text(&row["sourceThreadId"]) == cursor.st && id_text(&row["sourceItemId"]) == cursor.si
    }) {
        return index + usize::from(cursor.inclusive);
    }
    if let Some(ordinal) = cursor.o {
        return rows
            .iter()
            .position(|row| {
                row["visibility"] == "local"
                    && id_text(&row["sourceThreadId"]) == cursor.st
                    && row["item"]["ordinal"].as_i64().is_some_and(|o| {
                        o > ordinal || (o == ordinal && id_text(&row["sourceItemId"]) >= cursor.si)
                    })
            })
            .unwrap_or(rows.len());
    }
    rows.iter()
        .position(|row| {
            if cursor.inclusive {
                id_text(&row["sourceThreadId"]) == cursor.st
                    && row["item"]["ordinal"]
                        .as_i64()
                        .unwrap_or_else(|| position_of(row))
                        > cursor.p
            } else {
                position_of(row) >= cursor.p
            }
        })
        .unwrap_or(rows.len())
}

/// `selectOlderTimelinePage`: always admits one row so an oversized item cannot stall paging.
fn select_older(
    rows: &[Value],
    exclusive_end: usize,
    sequence: i64,
    policy: Policy,
    cost: &dyn Fn(&Value) -> f64,
    prefix: Option<&Prefix>,
    turn: Option<bool>,
) -> Page {
    let end = exclusive_end.min(rows.len());
    if end == 0 {
        return Page {
            items: Vec::new(),
            next_cursor: None,
            has_more_history: false,
            has_earlier_user_message: false,
        };
    }
    let candidates = &rows[..end];
    let starts = turn_starts(candidates, prefix.map(|p| &p.started_runs));
    let turn_limit = if prefix.is_some_and(|p| p.has_user_turn)
        || candidates.iter().any(|row| is_user_turn(&row["item"]))
    {
        policy.max_user_turns
    } else {
        None
    };
    let max_items = if turn_limit.is_none() {
        policy.max_items
    } else {
        policy.max_turn_items.unwrap_or(policy.max_items)
    };
    let mut selected: Vec<Value> = Vec::new();
    let mut encoded = 0.0;
    let (mut user_turns, mut raw_turns) = (0usize, 0usize);
    for index in (0..end).rev() {
        let row = &rows[index];
        if !selected.is_empty()
            && (selected.len() >= max_items
                || turn_limit.is_some_and(|limit| {
                    user_turns >= limit
                        || raw_turns >= policy.max_raw_turns.unwrap_or(MAX_RAW_TURNS)
                }))
        {
            break;
        }
        let bytes = cost(row);
        if !selected.is_empty() && encoded + bytes > policy.max_encoded_bytes {
            break;
        }
        selected.push(row.clone());
        encoded += bytes;
        if is_user_turn(&row["item"]) {
            user_turns += 1;
        }
        if starts[index] {
            raw_turns += 1;
        }
    }
    if user_turns == 0 && policy.trim_unmatched_turn {
        selected.truncate(policy.max_items);
    }
    selected.reverse();
    let oldest_index = selected
        .first()
        .and_then(|oldest| rows.iter().position(|row| same_source(row, oldest)));
    let has_more_history = oldest_index.is_some_and(|index| index > 0);
    let earlier = &rows[..oldest_index.unwrap_or(0)];
    let has_human_steer = has_more_history
        && user_turns == 0
        && selected
            .iter()
            .any(|row| is_human_user_message(&row["item"]));
    let has_earlier_user_message = has_more_history
        && user_turns == 0
        && if has_human_steer {
            prefix.is_some_and(|p| p.has_user_turn)
                || earlier.iter().any(|row| is_user_turn(&row["item"]))
        } else {
            prefix.is_some_and(|p| p.has_user_turn || p.has_human_user_message)
                || earlier
                    .iter()
                    .any(|row| is_human_user_message(&row["item"]))
        };
    let next_cursor = if has_more_history {
        selected.first().map(|oldest| {
            encode_cursor(
                sequence,
                &id_text(&oldest["sourceThreadId"]),
                &id_text(&oldest["sourceItemId"]),
                position_of(oldest),
                (oldest["visibility"] == "local")
                    .then(|| oldest["item"]["ordinal"].as_i64())
                    .flatten(),
                false,
                turn.map(Some),
            )
        })
    } else {
        None
    };
    Page {
        items: renumber(selected),
        next_cursor,
        has_more_history,
        has_earlier_user_message,
    }
}

fn is_local(thread_id: &Value, row: &Value) -> bool {
    row["visibility"] == "local" || id_text(&row["sourceThreadId"]) == id_text(thread_id)
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map_or(&[], Vec::as_slice)
}

fn pending_request_ids(projection: &Value) -> HashSet<String> {
    array(projection, "runtimeRequests")
        .iter()
        .filter(|request| request["status"] == "pending")
        .map(|request| id_text(&request["id"]))
        .collect()
}

/// `isRetainedDependency`.
fn is_retained_dependency(item: &Value, pending: &HashSet<String>) -> bool {
    match str_field(item, "type") {
        Some("run_interrupt_request") => true,
        Some("user_input_request" | "approval_request") => {
            pending.contains(&id_text(&item["requestId"]))
        }
        _ => false,
    }
}

/// `missingInterruptRequests`.
fn missing_interrupt_requests(rows: &[Value], page: &[Value]) -> Vec<Value> {
    let mut runs: HashSet<String> = page
        .iter()
        .filter(|row| row["item"]["type"] == "run_interrupt_result")
        .filter_map(|row| run_id(&row["item"]).map(str::to_owned))
        .collect();
    for row in page {
        if row["item"]["type"] == "run_interrupt_request"
            && let Some(run) = run_id(&row["item"])
        {
            runs.remove(run);
        }
    }
    if runs.is_empty() {
        return Vec::new();
    }
    rows.iter()
        .filter(|row| {
            row["item"]["type"] == "run_interrupt_request"
                && run_id(&row["item"]).is_some_and(|run| runs.contains(run))
        })
        .cloned()
        .collect()
}

const ACTIVE_RUN: [&str; 5] = ["queued", "preparing", "starting", "running", "waiting"];

fn status_in(record: &Value, statuses: &[&str]) -> bool {
    str_field(record, "status").is_some_and(|status| statuses.contains(&status))
}

fn field_in(record: &Value, key: &str, ids: &HashSet<String>) -> bool {
    str_field(record, key).is_some_and(|id| ids.contains(id))
}

/// What a window keeps of one thread's visible rows.
#[derive(Default)]
struct Selection {
    kept: HashSet<String>,
    /// The `deferredWork` of the kept items that stand for folded ones.
    folded: HashMap<String, Value>,
}

/// Where a window can begin.
pub struct Edge {
    /// The newest rows start here; `None` when the window can reach the thread's start.
    pub boundary: Option<i64>,
    /// The newest turns a person started, newest first.
    user_turns: Vec<i64>,
}

/// The lower edge of a window over one thread's visible items, which its messages and
/// notifications decide.
pub fn window_edge<'a>(
    items: impl Iterator<Item = &'a Value>,
    window: Window,
    has_run: &dyn Fn(&str) -> bool,
) -> Edge {
    let ordinal = |item: &Value| item["ordinal"].as_i64().unwrap_or(0);
    let mut starts: Vec<(i64, bool)> = Vec::new();
    let mut started: HashSet<&str> = HashSet::new();
    for item in items {
        let kind = str_field(item, "type");
        if !matches!(kind, Some("user_message" | "notification")) {
            continue;
        }
        if is_turn_start(item) {
            starts.push((ordinal(item), is_user_turn(item)));
        }
        if let Some(run) = run_id(item)
            && started.insert(run)
            && kind == Some("notification")
            && has_run(run)
        {
            starts.push((ordinal(item), false));
        }
    }
    starts.sort_unstable_by(|a, b| b.cmp(a));
    starts.truncate(MAX_RAW_TURNS + 2);
    let user_turns: Vec<i64> = starts
        .iter()
        .filter(|(_, user)| *user)
        .map(|(ordinal, _)| *ordinal)
        .take(window.user_turns + 2)
        .collect();
    let boundary = if user_turns.len() == window.user_turns + 2 {
        user_turns.last().copied()
    } else if starts.len() == MAX_RAW_TURNS + 2 {
        starts.last().map(|(ordinal, _)| *ordinal)
    } else {
        None
    };
    Edge {
        boundary,
        user_turns,
    }
}

/// `retainedWindowRows`: the rows of the newest turns, at most `limit` of them unless the newest
/// turn fits a page whole. `rows` are one thread's visible rows in order, `live` the ordinals of
/// the items of the run at work.
fn select_window(
    rows: &[Row],
    limit: usize,
    window: Window,
    has_run: &dyn Fn(&str) -> bool,
    fold: Option<(Fold, &FoldFacts)>,
    live: &[i64],
) -> Selection {
    let edge = window_edge(rows.iter().map(|row| row.item), window, has_run);
    let (boundary, user_turns) = (edge.boundary.unwrap_or(0), edge.user_turns);
    let mut folds = Folds::default();
    if let (Some((fold, facts)), Some(latest)) = (fold, user_turns.first()) {
        folds = fold_window(rows, fold, facts, boundary, *latest, limit, live);
    }
    let shown: Vec<&Row> = rows
        .iter()
        .filter(|row| !folds.omitted.contains(row.id))
        .collect();
    let newest_turn = user_turns.first().map_or(0, |start| {
        shown.iter().filter(|row| row.ordinal() >= *start).count()
    });
    let whole_turns = (1..=PAGE_POLICY.max_turn_items.unwrap_or(0)).contains(&newest_turn);
    let limit = if whole_turns && !folds.is_long && limit > 0 {
        TURN_SNAPSHOT_ROWS
    } else {
        limit
    };
    Selection {
        kept: shown
            .iter()
            .rev()
            .filter(|row| row.ordinal() >= boundary)
            .take(limit)
            .map(|row| row.id.to_owned())
            .collect(),
        folded: folds.folded,
    }
}

#[derive(Default)]
struct Folds<'a> {
    omitted: HashSet<&'a str>,
    folded: HashMap<String, Value>,
    /// The newest turn is over a page long even folded, so the window pages from inside it.
    is_long: bool,
}

fn fold_window<'a>(
    rows: &[Row<'a>],
    fold: Fold,
    facts: &FoldFacts,
    boundary: i64,
    latest: i64,
    limit: usize,
    live: &[i64],
) -> Folds<'a> {
    let mut folds = Folds::default();
    let mut first_work: HashMap<&str, i64> = HashMap::new();
    for row in rows.iter().filter(|row| row.is_deferrable_work()) {
        if let Some(run) = row.run() {
            first_work.entry(run).or_insert(row.ordinal());
        }
    }
    let may_fold = |row: &Row| {
        fold == Fold::Turn
            && row.is_turn_candidate()
            && row
                .run()
                .and_then(|run| first_work.get(run))
                .is_some_and(|work| *work < row.ordinal())
    };
    let tail = limit.max(TURN_SNAPSHOT_ROWS);
    let sure: BTreeSet<i64> = rows
        .iter()
        .rev()
        .filter(|row| row.ordinal() >= boundary && !row.is_work_type() && !may_fold(row))
        .map(Row::ordinal)
        .take(tail)
        .chain(
            live.iter()
                .rev()
                .copied()
                .filter(|ordinal| *ordinal >= boundary)
                .take(tail),
        )
        .collect();
    let newest = sure.iter().rev().take(tail);
    folds.is_long = newest.filter(|ordinal| **ordinal >= latest).count()
        > PAGE_POLICY.max_turn_items.unwrap_or(0);

    let mut put = |members: &[Row<'a>], turn: bool, subagents: bool| {
        folds.omitted.extend(members[1..].iter().map(|row| row.id));
        folds.folded.insert(
            members[0].id.to_owned(),
            folding::deferred_work(members, turn, subagents, |_| true),
        );
    };
    let mut segments: HashMap<&str, i64> = HashMap::new();
    let mut groups: HashMap<(&str, i64, Option<&str>), Vec<Row<'a>>> = HashMap::new();
    for row in rows {
        let Some(run) = row.run() else { continue };
        if row.item["type"] == "user_message" {
            segments.insert(run, row.ordinal());
        }
        if row.is_foldable_work() && !facts.is_blocked(run) {
            let segment = segments.get(run).copied().unwrap_or(0);
            groups
                .entry((run, segment, row.facts.attempt_id.as_deref()))
                .or_default()
                .push(*row);
        }
    }
    for group in groups.values().filter(|group| group.len() > INLINE_LIMIT) {
        put(group, false, false);
    }
    if fold == Fold::Turn && !folds_are_paged(folds.is_long, limit) {
        let latest_run = rows
            .first()
            .and_then(|row| facts.latest_started(row.thread));
        let subagents = Subagents::Settled { latest_run };
        for group in folding::plan(rows, fold, INLINE_LIMIT, subagents, None) {
            let members: Vec<Row> = group.rows.iter().map(|index| rows[*index]).collect();
            if members[0].run_completed() {
                put(&members, group.deferred_turn, group.deferred_subagents);
            }
        }
    }
    folds
}

/// Whole turns do not fold where a window pages from inside the newest one.
fn folds_are_paged(is_long: bool, limit: usize) -> bool {
    is_long || limit == 0
}

/// The run at work, which folds nothing: queued runs follow it.
fn live_run(projection: &Value) -> Option<&str> {
    let superseded: HashSet<&str> = array(projection, "attempts")
        .iter()
        .filter(|attempt| attempt["status"] == "superseded")
        .filter_map(run_id)
        .collect();
    array(projection, "runs")
        .iter()
        .filter(|run| is_active(run))
        .filter(|run| str_field(run, "id").is_some_and(|id| !superseded.contains(id)))
        .min_by_key(|run| run["ordinal"].as_i64())
        .and_then(|run| str_field(run, "id"))
}

/// The thread's own items of `getThreadSnapshotWindow`: the newest turns' items, the requests
/// their interrupt results answer, and the thread's newest item whatever its state.
fn window_items(
    projection: &Value,
    window: Window,
    fold: Option<(Fold, &FoldFacts)>,
) -> (HashSet<String>, HashMap<String, Value>) {
    let runs: HashSet<&str> = array(projection, "runs")
        .iter()
        .filter_map(|run| str_field(run, "id"))
        .collect();
    let visible: HashSet<&str> = array(projection, "visibleTurnItems")
        .iter()
        .filter_map(|row| str_field(row, "sourceItemId"))
        .collect();
    let items = array(projection, "turnItems");
    let no_facts = FoldFacts::default();
    let facts = fold.map_or(&no_facts, |(_, facts)| facts);
    let thread = str_field(&projection["thread"], "id").unwrap_or_default();
    let rows: Vec<Row> = items
        .iter()
        .filter_map(|item| {
            let id = str_field(item, "id").filter(|id| visible.contains(id))?;
            Some(Row {
                thread,
                id,
                item,
                facts: facts.of(id),
            })
        })
        .collect();
    let live: Vec<i64> = live_run(projection)
        .map(|live| {
            items
                .iter()
                .filter(|item| run_id(item) == Some(live))
                .filter_map(|item| item["ordinal"].as_i64())
                .collect()
        })
        .unwrap_or_default();
    let Selection { mut kept, folded } = select_window(
        &rows,
        window.rows,
        window,
        &|run| runs.contains(run),
        fold,
        &live,
    );
    let answered: HashSet<&str> = rows
        .iter()
        .filter(|row| row.item["type"] == "run_interrupt_result" && kept.contains(row.id))
        .filter_map(Row::run)
        .collect();
    kept.extend(
        items
            .last()
            .and_then(|item| str_field(item, "id"))
            .map(str::to_owned),
    );
    let cohort = items
        .iter()
        .filter(|item| {
            field_in(item, "id", &kept)
                || (item["type"] == "run_interrupt_request"
                    && item["status"] != "cancelled"
                    && run_id(item).is_some_and(|run| answered.contains(run)))
        })
        .filter_map(|item| str_field(item, "id").map(str::to_owned))
        .collect();
    (cohort, folded)
}

/// The rows a fork shows of the threads it came from, each cut to its own window. `rows` is the
/// whole visible timeline; `own` the window's own rows in it, and `items` all items it kept.
fn window_ancestry(
    rows: Vec<Value>,
    thread: &str,
    items: usize,
    window: Window,
    fold: Option<(Fold, &FoldFacts)>,
) -> Vec<Value> {
    let no_facts = FoldFacts::default();
    let facts = fold.map_or(&no_facts, |(_, facts)| facts);
    let is_marker = |row: &Value| row["item"]["type"] == "fork";
    let is_of = |row: &Value, thread: &str| {
        !is_marker(row) && str_field(row, "sourceThreadId") == Some(thread)
    };
    let mut limit = window.rows;
    let mut items = items;
    let mut thread = thread.to_owned();
    let mut kept: HashSet<String> = HashSet::new();
    let mut folded: HashMap<String, Value> = HashMap::new();
    let mut own: Vec<&Value> = rows.iter().filter(|row| is_of(row, &thread)).collect();
    let mut is_first = true;
    loop {
        kept.extend(own.iter().map(|row| id_text(&row["sourceItemId"])));
        let user_turns = own.iter().filter(|row| is_user_turn(&row["item"])).count();
        // Newer rows without a user turn page fully before inherited turns count.
        if limit > 0 && items >= limit && user_turns == 0 {
            break;
        }
        let Some(marker) = rows
            .iter()
            .find(|row| is_marker(row) && str_field(&row["item"], "threadId") == Some(&thread))
        else {
            break;
        };
        let source = id_text(&marker["sourceThreadId"]);
        kept.insert(id_text(&marker["sourceItemId"]));
        let is_fork = rows
            .iter()
            .any(|row| is_marker(row) && str_field(&row["item"], "threadId") == Some(&source));
        let is_only_counted =
            is_first && !is_fork && user_turns >= window.user_turns.max(PAGE_POLICY_TURNS);
        if user_turns > 0 && limit > 0 && !is_only_counted {
            limit = limit.max(TURN_SNAPSHOT_ROWS.saturating_sub(own.len()));
        }
        let inherited: Vec<Row> = rows
            .iter()
            .filter(|row| is_of(row, &source))
            .map(|row| Row::visible(row, facts))
            .collect();
        let selection = select_window(&inherited, limit, window, &|_| true, fold, &[]);
        folded.extend(selection.folded);
        own = rows
            .iter()
            .filter(|row| is_of(row, &source) && field_in(row, "sourceItemId", &selection.kept))
            .collect();
        items = own.len();
        thread = source;
        is_first = false;
    }
    let mut rows = rows;
    rows.retain(|row| field_in(row, "sourceItemId", &kept));
    for row in &mut rows {
        if let Some(work) = folded.remove(&id_text(&row["sourceItemId"])) {
            folding::with_deferred_work(&mut row["item"], work);
        }
    }
    rows
}

fn take_rows(projection: &mut Value, key: &str) -> Vec<Value> {
    match projection.get_mut(key) {
        Some(Value::Array(rows)) => std::mem::take(rows),
        _ => Vec::new(),
    }
}

/// Loads the items of the window where the projection has sketches of them. The visible rows of
/// the thread's other items go.
fn load_window(projection: &mut Value, shown: &HashSet<String>, bodies: &Bodies) {
    let mut items = take_rows(projection, "turnItems");
    let mut rows = take_rows(projection, "visibleTurnItems");
    let mut loaded: HashMap<&str, &Value> = HashMap::new();
    for item in &mut items {
        if field_in(item, "id", shown) {
            bodies.load(item);
        }
    }
    for item in &items {
        if let Some(id) = str_field(item, "id").filter(|id| shown.contains(*id)) {
            loaded.insert(id, item);
        }
    }
    let thread = &projection["thread"]["id"];
    rows.retain(|row| !is_local(thread, row) || field_in(row, "sourceItemId", shown));
    for row in &mut rows {
        if let Some(whole) = str_field(row, "sourceItemId").and_then(|id| loaded.get(id)) {
            row["item"] = (*whole).clone();
        }
    }
    projection["turnItems"] = Value::Array(items);
    projection["visibleTurnItems"] = Value::Array(rows);
}

/// `getThreadSnapshotWindow`: the records the newest turns' items refer to, and whatever is still
/// live. `presented_run` is the run the shell shows as the thread's latest.
pub fn snapshot_window(
    projection: &mut Value,
    presented_run: Option<&str>,
    window: Window,
    fold: Option<(Fold, &FoldFacts)>,
    bodies: &Bodies,
) {
    let ordinal = |item: &Value| item["ordinal"].as_i64().unwrap_or(0);
    let (shown, folded) = window_items(projection, window, fold);
    load_window(projection, &shown, bodies);
    let cohort: Vec<&Value> = array(projection, "turnItems")
        .iter()
        .filter(|item| field_in(item, "id", &shown))
        .collect();
    let items = cohort.len();
    let ids = |key: &str| -> HashSet<String> {
        cohort
            .iter()
            .filter_map(|row| str_field(row, key).map(str::to_owned))
            .collect()
    };

    let active_runs: HashSet<String> = array(projection, "runs")
        .iter()
        .filter(|run| status_in(run, &ACTIVE_RUN))
        .filter_map(|run| str_field(run, "id").map(str::to_owned))
        .collect();
    let of_settled_run = |record: &Value| {
        record["kind"] == "todo_list"
            && str_field(record, "runId").is_some_and(|run| !active_runs.contains(run))
    };
    let run_ids = ids("runId");
    // The newest list's owner, then its last list by item order.
    let run_ordinals: HashMap<&str, i64> = array(projection, "runs")
        .iter()
        .filter_map(|run| Some((str_field(run, "id")?, run["ordinal"].as_i64()?)))
        .collect();
    let lists: Vec<&Value> = array(projection, "plans")
        .iter()
        .filter(|plan| plan["kind"] == "todo_list" && plan["status"] != "superseded")
        .filter(|plan| run_id(plan).is_some_and(|run| run_ordinals.contains_key(run)))
        .collect();
    let owner = lists
        .iter()
        .max_by_key(|plan| {
            (
                run_id(plan).and_then(|run| run_ordinals.get(run).copied()),
                str_field(plan, "id"),
            )
        })
        .copied();
    let latest_list: Option<(String, String)> = owner.and_then(|owner| {
        let run = run_id(owner)?;
        let of_run: HashSet<&str> = lists
            .iter()
            .filter(|plan| run_id(plan) == Some(run))
            .filter_map(|plan| str_field(plan, "id"))
            .collect();
        let shown = array(projection, "turnItems")
            .iter()
            .filter(|item| item["type"] == "todo_list" && run_id(item) == Some(run))
            .filter(|item| str_field(item, "planId").is_some_and(|plan| of_run.contains(plan)))
            .max_by_key(|item| ordinal(item))
            .and_then(|item| str_field(item, "planId"))
            .filter(|_| of_run.len() > 1);
        Some((
            shown.or_else(|| str_field(owner, "id"))?.to_owned(),
            run.to_owned(),
        ))
    });
    let last_session_run = latest_list.as_ref().and_then(|_| {
        array(projection, "runs")
            .iter()
            .filter(|run| !run["providerThreadId"].is_null() && !run["startedAt"].is_null())
            .max_by_key(|run| run["ordinal"].as_i64())
            .and_then(|run| str_field(run, "id").map(str::to_owned))
    });
    let list_run = latest_list.as_ref().map(|(_, run)| run.clone());

    let mut nodes = ids("nodeId");
    let live = ["pending", "starting", "running", "waiting"];
    let mut keep = |record: &Value, key: &str| {
        if let Some(id) = str_field(record, key) {
            nodes.insert(id.to_owned());
        }
    };
    for node in array(projection, "nodes") {
        if status_in(node, &live) && !of_settled_run(node) {
            keep(node, "id");
        }
    }
    for attempt in array(projection, "attempts") {
        if status_in(attempt, &live) || field_in(attempt, "runId", &run_ids) {
            keep(attempt, "rootNodeId");
        }
    }
    for run in array(projection, "runs") {
        if status_in(run, &ACTIVE_RUN) || field_in(run, "id", &run_ids) {
            keep(run, "rootNodeId");
        }
    }
    for request in array(projection, "runtimeRequests") {
        if status_in(request, &["pending", "waiting"]) {
            keep(request, "nodeId");
        }
    }
    for subagent in array(projection, "subagents") {
        if status_in(subagent, &live) {
            keep(subagent, "parentNodeId");
        }
    }
    for turn in array(projection, "providerTurns") {
        if status_in(turn, &live[1..]) {
            keep(turn, "nodeId");
        }
    }
    let parents: HashMap<&str, &str> = array(projection, "nodes")
        .iter()
        .filter_map(|node| Some((str_field(node, "id")?, str_field(node, "parentNodeId")?)))
        .collect();
    let mut open: Vec<String> = nodes.iter().cloned().collect();
    while let Some(parent) = open.pop().and_then(|id| parents.get(id.as_str()).copied()) {
        if nodes.insert(parent.to_owned()) {
            open.push(parent.to_owned());
        }
    }

    let provider_threads = ids("providerThreadId");
    let provider_turns = ids("providerTurnId");
    let messages = ids("messageId");
    let plans = ids("planId");
    let checkpoints = ids("checkpointId");
    let handoffs = ids("contextHandoffId");
    let sessions: HashSet<String> = array(projection, "providerThreads")
        .iter()
        .filter(|thread| field_in(thread, "id", &provider_threads))
        .filter_map(|thread| str_field(thread, "providerSessionId").map(str::to_owned))
        .collect();
    let list_thread = list_run.as_deref().and_then(|list| {
        array(projection, "runs")
            .iter()
            .find(|run| run["id"] == list)
            .and_then(|run| str_field(run, "providerThreadId").map(str::to_owned))
    });
    let last_turn_checkpoint = array(projection, "checkpoints")
        .iter()
        .filter(|checkpoint| {
            checkpoint["status"] == "ready" && !checkpoint["appRunOrdinal"].is_null()
        })
        .max_by_key(|checkpoint| checkpoint["appRunOrdinal"].as_i64())
        .and_then(|checkpoint| str_field(checkpoint, "id").map(str::to_owned));
    let thread = projection["thread"]["id"].clone();
    let is = |record: &Value, id: Option<&str>| id.is_some() && str_field(record, "id") == id;
    let list_id = latest_list.as_ref().map(|(plan, _)| plan.as_str());

    // Rows below the window go, and the kept ones count positions from its start. An open
    // request keeps its card.
    let open_requests: HashSet<(String, String)> = array(projection, "runtimeRequests")
        .iter()
        .filter(|request| request["status"] == "pending")
        .map(|request| (id_text(&request["id"]), id_text(&request["nodeId"])))
        .collect();
    let is_open_card = |item: &Value| {
        matches!(
            str_field(item, "type"),
            Some("approval_request" | "user_input_request")
        ) && open_requests.contains(&(id_text(&item["requestId"]), id_text(&item["nodeId"])))
    };
    let user_messages: HashMap<String, String> = array(projection, "runs")
        .iter()
        .map(|run| (id_text(&run["id"]), id_text(&run["userMessageId"])))
        .collect();
    if let Some(rows) = projection["visibleTurnItems"].as_array_mut() {
        let mut kept = std::mem::take(rows);
        for row in &mut kept {
            if let Some(work) = folded.get(&id_text(&row["sourceItemId"])) {
                folding::with_deferred_work(&mut row["item"], work.clone());
            }
        }
        let thread = id_text(&thread);
        let mut shown = window_ancestry(kept, &thread, items, window, fold);
        shown
            .iter_mut()
            .for_each(|row| bodies.load(&mut row["item"]));
        *rows = renumber(shown);
    }
    for item in projection["turnItems"].as_array_mut().into_iter().flatten() {
        if let Some(work) = folded.get(&id_text(&item["id"])) {
            folding::with_deferred_work(item, work.clone());
        }
    }
    let mut retain = |key: &str, test: &dyn Fn(&Value) -> bool| {
        if let Some(rows) = projection[key].as_array_mut() {
            rows.retain(|row| test(row));
        }
    };
    retain("runs", &|run| {
        status_in(run, &ACTIVE_RUN)
            || field_in(run, "id", &run_ids)
            || is(run, presented_run)
            || is(run, list_run.as_deref())
            || is(run, last_session_run.as_deref())
    });
    retain("attempts", &|attempt| {
        status_in(attempt, &live) || field_in(attempt, "runId", &run_ids)
    });
    retain("nodes", &|node| field_in(node, "id", &nodes));
    retain("subagents", &|subagent| {
        status_in(subagent, &live)
            || subagent["status"] == "idle"
            || field_in(subagent, "runId", &run_ids)
            || field_in(subagent, "parentNodeId", &nodes)
    });
    retain("providerSessions", &|session| {
        status_in(session, &live[1..]) || field_in(session, "id", &sessions)
    });
    retain("providerThreads", &|row| {
        (row["appThreadId"] == thread && row["status"] == "active")
            || field_in(row, "id", &provider_threads)
            || field_in(row, "ownerNodeId", &nodes)
            || is(row, list_thread.as_deref())
    });
    retain("providerTurns", &|turn| {
        status_in(turn, &live[1..])
            || field_in(turn, "id", &provider_turns)
            || field_in(turn, "nodeId", &nodes)
    });
    retain("runtimeRequests", &|request| {
        status_in(request, &["pending", "waiting"])
            || field_in(request, "nodeId", &nodes)
            || field_in(request, "providerTurnId", &provider_turns)
    });
    if !window.prune_messages {
        retain("messages", &|message| {
            field_in(message, "id", &messages) || field_in(message, "runId", &active_runs)
        });
    }
    retain("plans", &|plan| {
        (plan["status"] == "active" && !of_settled_run(plan))
            || is(plan, list_id)
            || field_in(plan, "id", &plans)
    });
    retain("checkpointScopes", &|scope| {
        field_in(scope, "runId", &run_ids)
            || field_in(scope, "nodeId", &nodes)
            || scope["kind"] == "manual"
    });
    retain("checkpoints", &|checkpoint| {
        status_in(checkpoint, &["pending", "capturing"])
            || (checkpoint["runId"].is_null()
                && checkpoint["ordinalWithinScope"] == 0
                && checkpoint["status"] == "ready")
            || is(checkpoint, last_turn_checkpoint.as_deref())
            || field_in(checkpoint, "id", &checkpoints)
            || field_in(checkpoint, "runId", &run_ids)
            || field_in(checkpoint, "nodeId", &nodes)
    });
    retain("contextHandoffs", &|handoff| {
        status_in(handoff, &["pending", "ready"]) || field_in(handoff, "id", &handoffs)
    });
    retain("contextTransfers", &|transfer| {
        status_in(transfer, &["pending", "running", "waiting"])
            || field_in(transfer, "targetRunId", &run_ids)
            || field_in(transfer, "contextHandoffId", &handoffs)
    });
    retain("turnItems", &|item| {
        field_in(item, "id", &shown) || is_open_card(item)
    });
    let rows = projection["nodes"].as_array_mut();
    rows.into_iter()
        .flatten()
        .for_each(|node| bodies.load_node(node));
    if window.prune_messages {
        let items = array(projection, "turnItems");
        let kept = needed_messages(projection, items, messages, &user_messages, false);
        retain_messages(projection, &kept, &active_runs);
    }
    // A message whose item fell outside the window goes last.
    let mut messages = projection["messages"].take();
    if let Some(messages) = messages.as_array_mut() {
        sort_messages(messages, array(projection, "turnItems"));
    }
    projection["messages"] = messages;
}

fn is_active(run: &Value) -> bool {
    status_in(run, &ACTIVE_RUN)
}

fn latest_run(projection: &Value) -> Option<&Value> {
    array(projection, "runs")
        .iter()
        .max_by_key(|run| run["ordinal"].as_i64())
}

/// `isProviderNativeSubagentThread`.
fn is_native_child(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent"
        && thread["creationSource"] == "provider"
}

/// The messages a pruned window needs besides those in `ids`: what its runs, handoffs and
/// checkpoints name, the newest user message, and the last finished reply of each run a client
/// still shows. `user_messages` are the prompts by run; with `own_runs`, a finished run's prompt
/// is needed only while an item or checkpoint of the window belongs to it.
fn needed_messages(
    projection: &Value,
    turn_items: &[Value],
    mut ids: HashSet<String>,
    user_messages: &HashMap<String, String>,
    own_runs: bool,
) -> HashSet<String> {
    let mut reply_runs: HashSet<String> = array(projection, "runs")
        .iter()
        .filter(|run| is_active(run))
        .chain(latest_run(projection))
        .map(|run| id_text(&run["id"]))
        .collect();
    for thread in array(projection, "providerThreads") {
        let tasks = array(thread, "pendingBackgroundTasks");
        reply_runs.extend(
            tasks
                .iter()
                .filter_map(|task| run_id(task))
                .map(str::to_owned),
        );
    }
    let checkpoints = array(projection, "checkpoints");
    reply_runs.extend(checkpoints.iter().filter_map(run_id).map(str::to_owned));
    for handoff in array(projection, "contextHandoffs") {
        ids.extend(str_field(handoff, "summaryMessageId").map(str::to_owned));
    }
    let item_runs: HashSet<&str> = turn_items.iter().filter_map(run_id).collect();
    for run in array(projection, "runs") {
        let delivery = &run["delegatedCompletion"]["delivery"];
        ids.extend(str_field(delivery, "messageId").map(str::to_owned));
        let id = id_text(&run["id"]);
        if !own_runs || reply_runs.contains(&id) || item_runs.contains(id.as_str()) {
            ids.insert(id_text(&run["userMessageId"]));
        }
    }
    if !own_runs {
        ids.extend(
            reply_runs
                .iter()
                .filter_map(|run| user_messages.get(run).cloned()),
        );
    }
    let messages = array(projection, "messages");
    let at = |message: &Value, key: &str| {
        (
            str_field(message, key).and_then(crate::time::parse_iso),
            id_text(&message["id"]),
        )
    };
    let users = || messages.iter().filter(|message| message["role"] == "user");
    ids.extend(
        users()
            .map(|message| at(message, "updatedAt"))
            .max()
            .map(|(_, id)| id),
    );
    if is_native_child(&projection["thread"]) {
        ids.extend(
            users()
                .map(|message| at(message, "createdAt"))
                .min()
                .map(|(_, id)| id),
        );
    }
    let mut replies: HashMap<&str, (Option<i64>, String)> = HashMap::new();
    for message in messages {
        let Some(run) = run_id(message).filter(|run| reply_runs.contains(*run)) else {
            continue;
        };
        if message["role"] == "assistant" && message["streaming"] != true {
            let candidate = at(message, "createdAt");
            let newest = replies.entry(run).or_insert_with(|| candidate.clone());
            if candidate > *newest {
                *newest = candidate;
            }
        } else if own_runs && message["role"] == "user" {
            ids.insert(id_text(&message["id"]));
        }
    }
    ids.extend(replies.into_values().map(|(_, id)| id));
    ids
}

/// Keeps `ids` and what the live runs were asked or are saying.
fn retain_messages(projection: &mut Value, ids: &HashSet<String>, live_runs: &HashSet<String>) {
    if let Some(messages) = projection["messages"].as_array_mut() {
        messages.retain(|message| {
            field_in(message, "id", ids)
                || (field_in(message, "runId", live_runs)
                    && (message["role"] == "user" || message["streaming"] == true))
        });
    }
}

/// `messagesForBoundedProjection`.
fn bounded_messages(projection: &Value, turn_items: &[Value], prune: bool) -> Vec<Value> {
    if prune {
        let ids = turn_items
            .iter()
            .filter_map(|item| item.get("messageId").map(id_text))
            .collect();
        let ids = needed_messages(projection, turn_items, ids, &HashMap::new(), true);
        return array(projection, "messages")
            .iter()
            .filter(|message| {
                field_in(message, "id", &ids)
                    || message["streaming"] == true
                    || message["workflowScript"] == true
            })
            .cloned()
            .collect();
    }
    let mut message_ids: HashSet<String> = turn_items
        .iter()
        .filter_map(|item| item.get("messageId").map(id_text))
        .collect();
    let runs = array(projection, "runs");
    let latest = runs
        .iter()
        .fold(None::<&Value>, |latest, run| match latest {
            Some(current)
                if run["ordinal"].as_f64().unwrap_or(0.0)
                    <= current["ordinal"].as_f64().unwrap_or(0.0) =>
            {
                Some(current)
            }
            _ => Some(run),
        });
    let mut run_ids: HashSet<String> = HashSet::new();
    for run in runs {
        let active = matches!(
            str_field(run, "status"),
            Some("preparing" | "starting" | "running" | "waiting" | "queued")
        );
        if latest.is_some_and(|latest| latest["id"] == run["id"]) || active {
            run_ids.insert(id_text(&run["id"]));
            message_ids.insert(id_text(&run["userMessageId"]));
        }
    }
    array(projection, "messages")
        .iter()
        .filter(|message| {
            message_ids.contains(&id_text(&message["id"]))
                || run_id(message).is_some_and(|run| run_ids.contains(run))
                || message.get("delegatedCompletion").is_some()
                || message["workflowScript"] == true
        })
        .cloned()
        .collect()
}

/// `BoundedProjectionResult`.
pub struct Bounded {
    pub projection: Value,
    pub history_cursor: Option<String>,
    pub has_more_history: bool,
    pub latest_local_turn_ordinal: Option<i64>,
}

/// `buildBoundedThreadProjection` over a wire-projected projection.
pub fn bounded_projection(mut projection: Value, sequence: i64, prune_messages: bool) -> Bounded {
    let policy = PAGE_POLICY;
    let thread_id = projection["thread"]["id"].clone();
    let run_ordinals: HashMap<String, f64> = array(&projection, "runs")
        .iter()
        .map(|run| (id_text(&run["id"]), run["ordinal"].as_f64().unwrap_or(0.0)))
        .collect();
    let all_plans = take_rows(&mut projection, "plans");
    let all_handoffs = take_rows(&mut projection, "contextHandoffs");
    let mut latest_todo: Option<String> = None;
    let mut latest_todo_ordinal = -1.0;
    for plan in &all_plans {
        let ordinal = run_id(plan).and_then(|run| run_ordinals.get(run).copied());
        if plan["kind"] == "todo_list"
            && plan["status"] != "superseded"
            && let Some(ordinal) = ordinal
            && ordinal >= latest_todo_ordinal
        {
            latest_todo = Some(id_text(&plan["id"]));
            latest_todo_ordinal = ordinal;
        }
    }
    let is_latest_todo =
        |plan: &Value| latest_todo.as_deref() == Some(id_text(&plan["id"]).as_str());
    let is_open =
        |handoff: &Value| matches!(str_field(handoff, "status"), Some("pending" | "ready"));
    projection["plans"] = all_plans
        .iter()
        .filter(|plan| plan["status"] == "active" || is_latest_todo(plan))
        .cloned()
        .collect();
    projection["contextHandoffs"] = all_handoffs
        .iter()
        .filter(|handoff| is_open(handoff))
        .cloned()
        .collect();
    let messages = take_rows(&mut projection, "messages");
    let items = take_rows(&mut projection, "turnItems");
    let visible = take_rows(&mut projection, "visibleTurnItems");
    let control_bytes = bytes_of(&projection);
    projection["messages"] = Value::Array(messages);
    let latest_local_turn_ordinal = items
        .iter()
        .filter_map(|item| item["ordinal"].as_i64())
        .max();
    let pending = pending_request_ids(&projection);
    let reserve: f64 = items
        .iter()
        .filter(|item| is_retained_dependency(item, &pending))
        .map(bytes_of)
        .sum();
    let budget = (policy.max_encoded_bytes / 2.0 - reserve)
        .max(0.0)
        .max(policy.max_encoded_bytes - reserve - control_bytes - 1_024.0);
    let window_policy = Policy {
        max_encoded_bytes: budget,
        ..policy
    };
    let cost = |row: &Value| {
        let bytes = bytes_of(row);
        if is_local(&thread_id, row) {
            bytes + bytes_of(&row["item"])
        } else {
            bytes
        }
    };
    let window = select_older(
        &visible,
        visible.len(),
        sequence,
        window_policy,
        &cost,
        None,
        None,
    );
    let visible_rows = window.items;
    let mut turn_items: Vec<Value> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut put = |item: &Value, turn_items: &mut Vec<Value>| {
        let id = id_text(&item["id"]);
        match by_id.get(&id) {
            Some(&index) => turn_items[index] = item.clone(),
            None => {
                by_id.insert(id, turn_items.len());
                turn_items.push(item.clone());
            }
        }
    };
    let visible_local: HashSet<String> = visible_rows
        .iter()
        .filter(|row| is_local(&thread_id, row))
        .map(|row| id_text(&row["sourceItemId"]))
        .collect();
    for row in visible_rows.iter().filter(|row| is_local(&thread_id, row)) {
        put(&row["item"], &mut turn_items);
    }
    for item in &items {
        if is_retained_dependency(item, &pending) && !visible_local.contains(&id_text(&item["id"]))
        {
            put(item, &mut turn_items);
        }
    }
    let plan_ids: HashSet<String> = turn_items
        .iter()
        .filter(|item| matches!(str_field(item, "type"), Some("proposed_plan" | "todo_list")))
        .map(|item| id_text(&item["planId"]))
        .collect();
    let handoff_ids: HashSet<String> = turn_items
        .iter()
        .filter(|item| item["type"] == "handoff")
        .map(|item| id_text(&item["contextHandoffId"]))
        .collect();
    let plans: Vec<Value> = all_plans
        .iter()
        .filter(|plan| {
            plan["status"] == "active"
                || is_latest_todo(plan)
                || plan_ids.contains(&id_text(&plan["id"]))
        })
        .map(|plan| {
            if plan["status"] == "active" || is_latest_todo(plan) {
                return plan.clone();
            }
            let mut detail = plan.clone();
            if plan["kind"] == "proposed_plan" {
                detail["markdown"] = json!("");
            } else {
                detail["explanation"] = Value::Null;
            }
            detail["detailInTurnItem"] = json!(true);
            detail
        })
        .collect();
    let handoffs: Vec<Value> = all_handoffs
        .iter()
        .filter(|handoff| is_open(handoff) || handoff_ids.contains(&id_text(&handoff["id"])))
        .map(|handoff| {
            if is_open(handoff) {
                return handoff.clone();
            }
            let mut detail = handoff.clone();
            detail["summaryText"] = json!("");
            detail["detailInTurnItem"] = json!(true);
            detail
        })
        .collect();
    let messages = bounded_messages(&projection, &turn_items, prune_messages);
    let mut bounded = projection;
    bounded["plans"] = Value::Array(plans);
    bounded["contextHandoffs"] = Value::Array(handoffs);
    bounded["messages"] = Value::Array(messages);
    bounded["turnItems"] = Value::Array(turn_items);
    bounded["visibleTurnItems"] = Value::Array(visible_rows);
    Bounded {
        projection: bounded,
        history_cursor: window.next_cursor,
        has_more_history: window.has_more_history,
        latest_local_turn_ordinal,
    }
}

/// `isConversationHistoryItem`.
fn is_conversation(row: &Value) -> bool {
    !matches!(
        str_field(&row["item"], "type"),
        Some("command_execution" | "reasoning" | "file_change" | "dynamic_tool")
    )
}

fn is_entry(item: &Value, entry: &str) -> bool {
    str_field(item, "messageId").or_else(|| str_field(item, "id")) == Some(entry)
}

/// `olderHistoryPagePolicy`: a page on the way to an older entry stops at the turn holding it.
fn older_policy(rows: &[Value], end: usize, through: Option<&str>) -> Policy {
    let target = through.and_then(|entry| {
        rows[..end]
            .iter()
            .position(|row| is_entry(&row["item"], entry))
    });
    let Some(target) = target else {
        return OLDER_POLICY;
    };
    let turns = rows[target..end]
        .iter()
        .filter(|row| is_user_turn(&row["item"]))
        .count();
    Policy {
        max_user_turns: Some(turns + usize::from(!is_user_turn(&rows[target]["item"]))),
        ..JUMP_POLICY
    }
}

/// The parts of a thread's wire projection a history page is cut from.
#[derive(Clone, Copy)]
pub struct Timeline<'a> {
    pub thread_id: &'a str,
    pub sequence: i64,
    /// The visible timeline, numbered from 0.
    pub rows: &'a [Value],
    pub items: &'a [Value],
    pub subagents: &'a [Value],
    pub messages: &'a [Value],
    /// Read when the request folds work or opens a fold.
    pub facts: &'a FoldFacts,
    pub bodies: &'a Bodies<'a>,
}

/// What a history request asks for beyond its cursor.
#[derive(Default)]
pub struct PageRequest {
    /// Load back to this entry (`throughEntryId`).
    pub through: Option<String>,
    /// The client can hold a page with a gap before its cursor (`detach`).
    pub detach: bool,
    /// Messages without the work between them (`view=conversation`).
    pub conversation: bool,
    /// Leave out the completed work of long turns (`deferWork`, `deferTurns`).
    pub fold: Option<Fold>,
    /// Open a fold: the rows behind the item `through` (`view=work`).
    pub work: bool,
}

impl PageRequest {
    pub fn needs_facts(&self) -> bool {
        self.fold.is_some() || self.work
    }

    /// The folding whose facts the page needs of each item; opening a fold can plan whole turns.
    pub fn fold_read(&self) -> Option<Fold> {
        if self.work {
            Some(Fold::Turn)
        } else {
            self.fold
        }
    }
}

/// `getThreadHistoryPage`. `None` when a cursor opens no fold of this thread.
pub fn history_page(timeline: Timeline, cursor: &Cursor, request: &PageRequest) -> Option<Value> {
    if request.work {
        return work_page(timeline, cursor, request.through.as_deref()?);
    }
    if let (true, Some(entry)) = (request.detach, &request.through)
        && let Some(page) = detached_page(timeline, cursor, entry, request)
    {
        return Some(page);
    }
    let end = cursor_end_index(timeline.rows, cursor);
    let policy = older_policy(timeline.rows, end, request.through.as_deref());
    // A jump that cannot leave a gap loads every row up to its target, so the work on the way
    // all stays folded until its turn is opened.
    let inline_limit = if request.through.is_none() || request.detach {
        INLINE_LIMIT
    } else {
        1
    };
    let retain = request.through.as_deref();
    Some(folded_page(
        timeline,
        end,
        policy,
        request,
        inline_limit,
        retain,
    ))
}

/// The page that ends before row `end` of the whole timeline, cut from the timeline without its
/// folded rows.
fn folded_page(
    timeline: Timeline,
    end: usize,
    policy: Policy,
    request: &PageRequest,
    inline_limit: usize,
    retain: Option<&str>,
) -> Value {
    let Some(fold) = request.fold else {
        return page_before(timeline, timeline.rows, end, policy, request.conversation);
    };
    let latest_run = timeline.facts.latest_started(timeline.thread_id);
    let folded = folding::defer_rows(
        timeline.rows,
        timeline.facts,
        fold,
        inline_limit,
        retain,
        latest_run,
    );
    // Folding can hide the cursor's row; the page then ends at the first row kept from there on.
    let end = folded
        .iter()
        .position(|row| position_of(row) >= i64::try_from(end).unwrap_or(i64::MAX))
        .unwrap_or(folded.len());
    page_before(timeline, &folded, end, policy, request.conversation)
}

/// `selectDeferredWorkPage`: the newest rows a fold stands for, back to its first item `through`.
fn work_page(timeline: Timeline, cursor: &Cursor, through: &str) -> Option<Value> {
    let rows = timeline.rows;
    let end = cursor_end_index(rows, cursor);
    let start = rows
        .iter()
        .position(|row| str_field(row, "sourceItemId") == Some(through))
        .filter(|start| *start < end)?;
    let anchor = Row::visible(&rows[start], timeline.facts);
    let run = anchor.run();
    let restored = (cursor.turn.is_some()
        && rows[start]["visibility"] == "inherited"
        && anchor.facts.run_status.as_deref() == Some("rolled_back"))
    .then(|| {
        let mut facts = timeline.facts.clone();
        let mine = rows.iter().filter(|row| {
            row["visibility"] == "inherited"
                && str_field(row, "sourceThreadId") == Some(anchor.thread)
                && run_id(&row["item"]) == run
        });
        facts.restore_run(mine.map(|row| id_text(&row["sourceItemId"])));
        facts
    });
    let facts = restored.as_ref().unwrap_or(timeline.facts);
    let all: Vec<Row> = rows.iter().map(|row| Row::visible(row, facts)).collect();
    let anchor = all[start];
    let opened: Vec<usize> = if let Some(subagents) = cursor.turn {
        let subagents = if subagents {
            Subagents::Include
        } else {
            Subagents::Exclude
        };
        let only = (anchor.thread, run.unwrap_or_default());
        folding::plan(&all, Fold::Turn, 0, subagents, Some(only))
            .into_iter()
            .map(|group| group.rows)
            .find(|group| group[0] == start)?
            .into_iter()
            .filter(|index| *index < end)
            .collect()
    } else {
        (start..end)
            .filter(|index| {
                let row = &all[*index];
                row.thread == anchor.thread
                    && row.run() == run
                    && row.facts.attempt_id == anchor.facts.attempt_id
                    && row.is_deferrable_work()
            })
            .collect()
    };
    let opened: Vec<Value> = opened
        .into_iter()
        .map(|index| rows[index].clone())
        .collect();
    let page = select_older(
        &opened,
        opened.len(),
        timeline.sequence,
        OLDER_POLICY,
        &|_| 0.0,
        None,
        cursor.turn,
    );
    let (loaded, costs) = load_newest(timeline, &page.items, OLDER_POLICY, false, cursor.turn);
    let bounded = select_older(
        &loaded,
        loaded.len(),
        timeline.sequence,
        OLDER_POLICY,
        &|row| costs[&position_of(row)],
        None,
        cursor.turn,
    );
    let mut out = page_fields(timeline, &page, bounded.items.clone(), &bounded, false);
    if cursor.turn.is_some() {
        let ids: HashSet<String> = bounded
            .items
            .iter()
            .filter(|row| {
                row["item"]["type"] == "assistant_message"
                    && id_text(&row["sourceThreadId"]) == timeline.thread_id
            })
            .map(|row| id_text(&row["item"]["messageId"]))
            .collect();
        let mut messages: Vec<Value> = timeline
            .messages
            .iter()
            .filter(|message| field_in(message, "id", &ids))
            .cloned()
            .collect();
        messages.sort_by_cached_key(|message| {
            (id_text(&message["createdAt"]), id_text(&message["id"]))
        });
        if !messages.is_empty() {
            out.insert("messages".into(), Value::Array(messages));
        }
        out.insert("deferredTurn".into(), json!(true));
    }
    Some(Value::Object(out))
}

/// `readDetachedHistoryPage`: the page around an entry far behind the cursor. `None` when the
/// entry is near, absent, or out of the page's reach.
fn detached_page(
    timeline: Timeline,
    cursor: &Cursor,
    entry: &str,
    request: &PageRequest,
) -> Option<Value> {
    // A fork shows rows of other threads, which a client cannot place beside a gap.
    let forked = timeline
        .rows
        .iter()
        .any(|row| id_text(&row["sourceThreadId"]) != timeline.thread_id);
    if cursor.st != timeline.thread_id || forked {
        return None;
    }
    let items = timeline.items;
    let ordinal = |item: &Value| item["ordinal"].as_i64();
    let by_id = |id: &str| items.iter().find(|item| str_field(item, "id") == Some(id));
    let from = by_id(&cursor.si).and_then(ordinal).or(cursor.o)?;
    let target = items
        .iter()
        .find(|item| {
            matches!(
                str_field(item, "type"),
                Some("user_message" | "assistant_message")
            ) && str_field(item, "messageId") == Some(entry)
        })
        .or_else(|| by_id(entry))
        .and_then(ordinal)?;
    let between: Vec<&Value> = items
        .iter()
        .filter(|item| ordinal(item).is_some_and(|ordinal| ordinal > target && ordinal < from))
        .collect();
    if between.len() <= DETACH_MIN_ROWS {
        return None;
    }
    let lead = between.get(DETACHED_LEAD_ROWS).copied();
    let near = between.get(DETACHED_TRAILING_ROWS).copied();
    // Ending where a turn starts keeps the gap between turns.
    let turns: Vec<usize> = between[..=DETACHED_LEAD_ROWS]
        .iter()
        .enumerate()
        .filter(|(_, item)| is_user_turn(item))
        .map(|(index, _)| index)
        .take(DETACHED_LEAD_TURNS)
        .collect();
    let primary = turns
        .last()
        .filter(|reach| turns.len() == DETACHED_LEAD_TURNS || **reach * 2 >= DETACHED_LEAD_ROWS)
        .map(|index| between[*index])
        .or(lead);
    let policy = Policy {
        max_user_turns: Some(DETACHED_USER_TURNS),
        max_items: 500,
        trim_unmatched_turn: false,
        ..PAGE_POLICY
    };
    // The byte limit can end a page before it reaches the entry; then it ends closer to it.
    for end in [primary, near].into_iter().flatten() {
        let at = Cursor {
            st: timeline.thread_id.to_owned(),
            si: id_text(&end["id"]),
            p: 0,
            o: ordinal(end),
            inclusive: false,
            turn: None,
        };
        let end = cursor_end_index(timeline.rows, &at);
        let mut page = folded_page(timeline, end, policy, request, INLINE_LIMIT, Some(entry));
        let reached = array(&page, "items").iter().any(|row| {
            str_field(&row["item"], "id") == Some(entry)
                || str_field(&row["item"], "messageId") == Some(entry)
        });
        if reached {
            if let Some(page) = page.as_object_mut() {
                page.shift_remove("hasEarlierUserMessage");
                page.insert("detached".into(), json!(true));
            }
            return Some(page);
        }
    }
    None
}

/// The newest of `rows` that fit the policy's bytes as sent, oldest first, and the first that does
/// not (`materializeBounded`). Rows get their places in the whole timeline back; costs are by
/// place.
fn load_newest(
    timeline: Timeline,
    rows: &[Value],
    policy: Policy,
    conversation_only: bool,
    turn: Option<bool>,
) -> (Vec<Value>, HashMap<i64, f64>) {
    let places: HashMap<(&str, &str), usize> = timeline
        .rows
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(index, row)| Some((source_of(row)?, index)))
        .collect();
    let sizes = |records: &[Value]| -> HashMap<String, f64> {
        records
            .iter()
            .map(|record| (id_text(&record["id"]), bytes_of(record)))
            .collect()
    };
    let subagents = sizes(timeline.subagents);
    let messages = if turn.is_some() {
        sizes(timeline.messages)
    } else {
        HashMap::new()
    };
    let mut counted: HashSet<String> = HashSet::new();
    let mut costs = HashMap::new();
    let mut loaded: Vec<Value> = Vec::new();
    let mut wire = 0.0;
    for row in rows.iter().rev() {
        if conversation_only && !is_conversation(row) {
            continue;
        }
        let place = source_of(row)
            .and_then(|source| places.get(&source).copied())
            .unwrap_or(0);
        let mut row = row.clone();
        timeline.bodies.load(&mut row["item"]);
        row["position"] = json!(place);
        let mut bytes = bytes_of(&row);
        let record = match str_field(&row["item"], "type") {
            Some("subagent") => Some(("subagentId", &subagents)),
            Some("assistant_message") => Some(("messageId", &messages)),
            _ => None,
        };
        if let Some((key, sizes)) = record
            && id_text(&row["sourceThreadId"]) == timeline.thread_id
        {
            let id = id_text(&row["item"][key]);
            if let Some(size) = sizes.get(&id)
                && counted.insert(id)
            {
                bytes += size;
            }
        }
        costs.insert(position_of(&row), bytes);
        wire += bytes;
        let exhausted = !loaded.is_empty() && wire > policy.max_encoded_bytes;
        loaded.push(row);
        if exhausted {
            break;
        }
    }
    loaded.reverse();
    (loaded, costs)
}

fn source_of(row: &Value) -> Option<(&str, &str)> {
    Some((
        str_field(row, "sourceThreadId")?,
        str_field(row, "sourceItemId")?,
    ))
}

/// `OrchestrationV2ThreadHistoryPage` without the parts only an opened fold has. `page` was
/// chosen by rows and turns, `bounded` from it by size.
fn page_fields(
    timeline: Timeline,
    page: &Page,
    items: Vec<Value>,
    bounded: &Page,
    has_earlier: bool,
) -> Map<String, Value> {
    let subagent_ids: HashSet<String> = items
        .iter()
        .filter(|row| {
            row["item"]["type"] == "subagent"
                && id_text(&row["sourceThreadId"]) == timeline.thread_id
        })
        .map(|row| id_text(&row["item"]["subagentId"]))
        .collect();
    let mut subagents: Vec<Value> = timeline
        .subagents
        .iter()
        .filter(|subagent| subagent_ids.contains(&id_text(&subagent["id"])))
        .cloned()
        .collect();
    subagents.sort_by(|left, right| {
        let started = |s: &Value| str_field(s, "startedAt").unwrap_or_default().to_owned();
        started(left)
            .cmp(&started(right))
            .then_with(|| id_text(&left["id"]).cmp(&id_text(&right["id"])))
    });
    let mut out = Map::new();
    out.insert("snapshotSequence".into(), json!(timeline.sequence));
    out.insert("items".into(), Value::Array(items));
    out.insert(
        "nextCursor".into(),
        json!(if bounded.has_more_history {
            &bounded.next_cursor
        } else {
            &page.next_cursor
        }),
    );
    out.insert(
        "hasMoreHistory".into(),
        json!(bounded.has_more_history || page.has_more_history),
    );
    if has_earlier {
        out.insert("hasEarlierUserMessage".into(), json!(true));
    }
    if !subagents.is_empty() {
        out.insert("subagents".into(), Value::Array(subagents));
    }
    out
}

/// The page of history that ends before `end` of `shown`, the timeline as folded for the client.
fn page_before(
    timeline: Timeline,
    shown: &[Value],
    end: usize,
    policy: Policy,
    conversation: bool,
) -> Value {
    let Timeline { sequence, rows, .. } = timeline;
    let page = select_older(shown, end, sequence, policy, &|_| 0.0, None, None);
    let place = |row: &Value| {
        rows.iter()
            .position(|candidate| same_source(candidate, row))
            .unwrap_or(0)
    };
    let page_end = page.items.last().map_or(0, |last| place(last) + 1);
    let conversation_only = conversation
        && rows[..page_end]
            .iter()
            .any(|row| is_user_turn(&row["item"]));
    let (loaded, costs) = load_newest(timeline, &page.items, policy, conversation_only, None);
    let before: &[Value] = loaded
        .first()
        .or(page.items.first())
        .map_or(&[], |row| &rows[..place(row)]);
    let mut prefix = Prefix::default();
    for row in before {
        let item = &row["item"];
        if let Some(run) = run_id(item)
            && matches!(
                str_field(item, "type"),
                Some("user_message" | "notification")
            )
        {
            prefix.started_runs.insert(run.to_owned());
        }
        prefix.has_user_turn |= is_user_turn(item);
        prefix.has_human_user_message |= is_human_user_message(item);
    }
    let bounded = select_older(
        &loaded,
        loaded.len(),
        sequence,
        policy,
        &|row| costs[&position_of(row)],
        Some(&prefix),
        None,
    );
    let requests = if bounded
        .items
        .iter()
        .any(|row| row["item"]["type"] == "run_interrupt_result")
    {
        missing_interrupt_requests(rows, &bounded.items)
    } else {
        Vec::new()
    };
    let mut items = renumber(
        requests
            .into_iter()
            .chain(bounded.items.iter().cloned())
            .collect(),
    );
    items.retain(|row| !conversation || is_conversation(row));
    let has_earlier = if bounded.has_more_history {
        bounded.has_earlier_user_message
    } else {
        page.has_more_history && page.has_earlier_user_message
    };
    Value::Object(page_fields(timeline, &page, items, &bounded, has_earlier))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_in_node_key_order() {
        let cursor = encode_cursor(42, "t", "i", 3, Some(7), false, None);
        let json = String::from_utf8(BASE64URL.decode(&cursor).unwrap()).unwrap();
        assert_eq!(json, r#"{"v":1,"seq":42,"st":"t","si":"i","p":3,"o":7}"#);
        let decoded = decode_cursor(&cursor).unwrap();
        assert_eq!(
            (
                decoded.st.as_str(),
                decoded.si.as_str(),
                decoded.p,
                decoded.o
            ),
            ("t", "i", 3, Some(7))
        );
        assert!(decode_cursor("abc").is_none());
        assert!(
            decode_cursor(&BASE64URL.encode(r#"{"v":2,"seq":1,"st":"t","si":"i","p":0}"#))
                .is_none()
        );
    }
}
