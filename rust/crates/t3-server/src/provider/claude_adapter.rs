//! The Claude adapter's mapping from Claude Code stream-json messages (the SDK's `SDKMessage`s)
//! to T3 domain events (`apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts`: the
//! streamed text and thinking segments, `classifyClaudeNativeTool` + the tool artifacts,
//! `can_use_tool` approvals, token usage from assistant messages and the result's turn usage).
//!
//! Ported for a root turn of a top-level thread: subagents, background tasks, MCP tool
//! presentation, AskUserQuestion, plan mode and compaction are not mapped here.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::provider::acp_adapter::with_plan_step_durations;
use crate::provider::claude_launch::auto_compact_threshold;
use crate::provider::claude_tools::{
    self, ToolOutput, classify, is_result_error, non_execution_kind, result_entries,
};
use crate::time::now_iso;

pub const DRIVER: &str = "claudeAgent";
pub const TEXT_FLUSH_INTERVAL_MS: u64 = 50;

#[derive(Clone)]
pub struct ClaudeContext {
    pub thread_id: String,
    pub run_id: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub provider_session_id: String,
    pub instance_id: String,
    pub attempt_id: String,
    pub provider_turn_ordinal: i64,
    pub model: String,
    /// The catalog window for the selected model and options, ahead of what Claude reports.
    pub context_window: Option<i64>,
    /// The latest plan of each kind per thread (`latestPlanByKind`), kept across turns.
    pub latest_plans: LatestPlans,
    pub tasks: super::claude_tasks::Tasks,
    /// The tokens Claude compacts at, when a setting names them.
    pub auto_compact_window: Option<i64>,
}

/// `latestPlanByKind`: `<threadId>:<kind>` → the plan artifact last emitted.
pub type LatestPlans = std::sync::Arc<std::sync::Mutex<HashMap<String, Value>>>;

impl ClaudeContext {
    /// `turn:<attemptId>`: Claude has no turn id of its own.
    pub fn native_turn_id(&self) -> String {
        format!("turn:{}", self.attempt_id)
    }

    pub fn provider_turn_id(&self) -> String {
        format!(
            "provider-turn:provider:{DRIVER}:native-turn:{}",
            ids::enc(&self.native_turn_id())
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextKind {
    Text,
    Thinking,
}

struct Segment {
    key: String,
    kind: TextKind,
    message_id: String,
    started_at: String,
    text: String,
    dirty: bool,
    completed: bool,
}

#[derive(Clone)]
pub(crate) struct Tool {
    pub(crate) name: String,
    pub(crate) input: Value,
    pub(crate) started_at: String,
    pub(crate) completed: bool,
    /// `mcpToolPresentation`: `title`, `toolIcon` and `toolSource` for an MCP tool.
    pub(crate) presentation: Value,
    pub(crate) output: ToolOutput,
    /// `toolNonExecutionKind`: why Claude says the call never ran.
    pub(crate) non_execution_kind: Option<String>,
    /// The child thread and its root node, for a subagent's call (no run of its own).
    pub(crate) child: Option<(String, String)>,
}

impl Tool {
    /// A call only its result announced.
    pub(crate) fn unannounced(block: &Value, at: &str) -> Self {
        Self {
            name: claude_tools::name_from_result(block),
            input: json!({}),
            started_at: at.to_owned(),
            completed: false,
            presentation: json!({}),
            output: ToolOutput::default(),
            non_execution_kind: None,
            child: None,
        }
    }

    /// The call as a subagent's, on its child thread.
    pub(crate) fn on(mut self, child: &super::claude_subagents::ChildThread) -> Self {
        self.child = Some((child.thread.clone(), child.root.clone()));
        self
    }
}

/// The tool calls an assistant frame of a subagent makes.
pub(crate) fn child_tools(frame: &Value, at: &str) -> Vec<(String, Tool)> {
    let presentations = tool_presentations(frame);
    frame["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| frame["type"] == "assistant" && is_tool_use(block))
        .map(|block| {
            let id = block["id"].as_str().unwrap_or_default().to_owned();
            let name = block["name"].as_str().unwrap_or_default().to_owned();
            let presentation = presentations.get(&id).cloned().unwrap_or_else(|| {
                mcp_tool_presentation(
                    Some(&name.replacen("mcp__claude_ai_", "mcp__", 1)),
                    &Value::Null,
                )
            });
            let tool = Tool {
                name,
                input: block["input"].clone(),
                started_at: at.to_owned(),
                completed: false,
                presentation,
                output: ToolOutput::default(),
                non_execution_kind: None,
                child: None,
            };
            (id, tool)
        })
        .collect()
}

/// The settled call's output and status (`settleToolCall`). `stopped`: Stop denied the call.
pub(crate) fn settle_tool(
    tool: &mut Tool,
    frame: &Value,
    block: &Value,
    output: ToolOutput,
    stopped: bool,
) -> String {
    let id = block["tool_use_id"].as_str().unwrap_or_default();
    let forged = tool.name.starts_with("mcp__")
        && output
            .value()
            .is_some_and(|value| super::mcp_app::forged(&value));
    tool.output = if forged {
        ToolOutput::structured(json!({"result": output.value()}))
    } else {
        output
    };
    tool.non_execution_kind = non_execution_kind(frame, id);
    match tool.non_execution_kind.as_deref() {
        Some(kind @ ("cancelled" | "interrupted")) => kind,
        _ if !is_result_error(block) => "completed",
        _ if stopped => "interrupted",
        _ => "failed",
    }
    .to_owned()
}

/// `jsonStringifyForTool`.
pub(crate) fn json_for_tool(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// What Claude asked, which decides the shape of the answer.
#[derive(Clone)]
pub enum Reply {
    Tool,
    /// `AskUserQuestion`.
    Questions,
    /// The `resume_return` dialog, asked as this question.
    ResumeDialog(String),
    /// An MCP server's request: what accepting answers, and the session grant it can leave.
    Elicitation {
        acceptance: Value,
        /// `None` for T3's own request, whose answer goes back to it by its message.
        grant: Option<(String, String)>,
        message: String,
    },
}

#[derive(Clone)]
pub struct Pending {
    pub control_id: String,
    pub tool_use_id: String,
    pub input: Value,
    pub request: Value,
    pub node: Value,
    pub turn_item: Value,
    pub reply: Reply,
    pub tool_name: String,
    /// The CLI's `permission_suggestions`, granted for the session on `acceptForSession`.
    pub suggestions: Value,
}

pub struct ClaudeTurn {
    pub ctx: ClaudeContext,
    segments: Vec<Segment>,
    /// `(message id, block index)` → segment key, from the stream's content blocks.
    blocks: HashMap<(String, i64), String>,
    counters: HashMap<(String, &'static str), usize>,
    /// Text blocks each message's snapshots carried so far (`assistant.snapshotBlockIndex`).
    snapshot_text_index: HashMap<String, usize>,
    /// Assistant snapshot uuids already handled (`reasoning.snapshots`).
    snapshots: std::collections::HashSet<String>,
    current_message: Option<String>,
    pub(crate) tools: HashMap<String, Tool>,
    /// Plan ids by projection item (`context.planIds`).
    plan_ids: HashMap<String, String>,
    turn_started_at: String,
    native_ref_strong: bool,
    model: Option<String>,
    token_usage: Option<Value>,
    /// The root message's streamed usage (`streamUsage`): its id, usage, and request start.
    stream_usage: Option<StreamUsage>,
    /// Models on the turn's root assistant messages, in order (`rootModels`).
    root_models: Vec<String>,
    /// The window Claude Code reported for this model, when the catalog has none.
    pub reported_window: Option<i64>,
    pub interrupted: bool,
    /// The last root assistant message's uuid (`nativeMessageCursor`): where a rewind or fork
    /// resumes the session.
    pub native_message_cursor: Option<String>,
    /// The session's subagents, lent to the turn while it runs.
    pub subagents: super::claude_subagents::Registry,
    /// Subagents this turn registered (`context.subagentsByTaskId` / `subagentsByToolUseId`).
    pub(crate) turn_subagent_tasks: std::collections::HashSet<String>,
    pub(crate) turn_subagent_tool_uses: HashMap<String, String>,
    /// Background command tasks, which are not subagents (`ignoredTaskIds`).
    pub(crate) ignored_tasks: std::collections::HashSet<String>,
    /// The thread the turn runs on (`input.appThread`) and the run's model selection.
    pub app_thread: Value,
    pub run_model_selection: Value,
    /// A continuation run (`isClaudeProviderContinuationTurn`): it sent no prompt and ingests a
    /// held wake.
    pub continuation: bool,
    /// Its own prompt asked for Auto, so a session Claude opened in another mode says so.
    pub wants_auto: bool,
    /// The apps the settling calls show, by tool use.
    pub(crate) apps: HashMap<String, Value>,
    /// The provider thread as last published, the base of roster updates.
    pub provider_thread: Value,
    /// The run a subagent's events belong to while they are built: the run that launched it,
    /// which a later turn's run does not replace.
    pub(crate) event_run: Option<String>,
    /// The frame being ingested was read while no turn ran (a held wake).
    pub(crate) idle_frame: bool,
    /// Finished: it only takes the frames a running subagent sends while the root is idle.
    pub(crate) settled: bool,
    /// Usage of the segments steers cut short (`steeredSegmentUsage`).
    steered_segments: Vec<Value>,
    /// Their ledger growth (`steeredLedgerUsage`); unknown once one segment's is.
    steered_ledger: Option<(i64, i64)>,
    pub(crate) outcome: super::claude_outcome::Outcome,
    /// Text still open is being cut off, not finished (`cutOffStreamedText`).
    cutting_off: bool,
    /// The last root reply's segment (`assistant.lastReply`).
    last_reply: Option<String>,
    /// Claude answered after its goal was set, so it checked the goal (`goalCheckedTurns`).
    pub(crate) goal_checked: bool,
}

struct StreamUsage {
    message_id: String,
    usage: Value,
    requested_at: Option<std::time::SystemTime>,
}

/// `optionalClaudeUsageTokenCount`.
fn token_count(value: &Value) -> Option<i64> {
    value
        .as_f64()
        .filter(|count| count.is_finite() && *count >= 0.0)
        .map(|count| count.round() as i64)
}

/// `claudeMessageInputTokens`.
fn message_input_tokens(usage: &Value) -> i64 {
    [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .map(|key| token_count(&usage[*key]).unwrap_or(0))
    .sum()
}

/// Per-model `(input, output)` totals from the result's `modelUsage`, which grows for the life
/// of one CLI process (`ClaudeModelLedger`).
pub type Ledger = Vec<(String, (i64, i64))>;

/// `claudeModelLedger`: unknown when absent or empty.
pub fn model_ledger(model_usage: &Value) -> Option<Ledger> {
    let entries = model_usage
        .as_object()
        .filter(|entries| !entries.is_empty())?;
    let mut ledger = Vec::new();
    for (model, fields) in entries {
        let input = token_count(&fields["inputTokens"])?;
        let output = token_count(&fields["outputTokens"])?;
        let cache_read = token_count(&fields["cacheReadInputTokens"]).unwrap_or(0);
        let cache_write = token_count(&fields["cacheCreationInputTokens"]).unwrap_or(0);
        ledger.push((model.clone(), (input + cache_read + cache_write, output)));
    }
    Some(ledger)
}

/// `claudeReportedContextWindows`.
pub fn reported_windows(model_usage: &Value) -> Vec<(String, i64)> {
    model_usage
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(model, entry)| {
            token_count(&entry["contextWindow"])
                .filter(|window| *window > 0)
                .map(|window| (model.clone(), window))
        })
        .collect()
}

/// `claudeLedgerDelta`: growth since `previous`; unknown without a baseline or when a counter
/// goes backwards.
pub fn ledger_delta(previous: Option<&Ledger>, current: Option<&Ledger>) -> Option<(i64, i64)> {
    let (previous, current) = (previous?, current?);
    let find = |ledger: &Ledger, model: &str| {
        ledger
            .iter()
            .find(|(name, _)| name == model)
            .map(|(_, counts)| *counts)
    };
    for (model, before) in previous {
        let after = find(current, model)?;
        if after.0 < before.0 || after.1 < before.1 {
            return None;
        }
    }
    Some(
        current
            .iter()
            .fold((0, 0), |(input, output), (model, after)| {
                let before = find(previous, model).unwrap_or((0, 0));
                (input + after.0 - before.0, output + after.1 - before.1)
            }),
    )
}

/// `resolveClaudeReportedModelSlug`, for catalog slugs and their dated ids.
fn reported_model_slug(reported: &str) -> String {
    let catalog = super::status::claude_in_catalog;
    if catalog(reported) {
        return reported.to_owned();
    }
    let undated = reported
        .rsplit_once('-')
        .filter(|(_, date)| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
        .map(|(base, _)| base);
    match undated {
        Some(base) if catalog(base) => base.to_owned(),
        _ => reported.to_owned(),
    }
}

/// `normalizeClaudeTurnTokenUsage` for a turn without steered segments or subagents.
fn add_ledger(left: Option<(i64, i64)>, right: Option<(i64, i64)>) -> Option<(i64, i64)> {
    Some((left?.0 + right?.0, left?.1 + right?.1))
}

/// `withEarlierSegmentUsage`: each SDK result reports only its own segment, so the billed
/// counts of the segments steers cut short are added to the final one.
fn with_earlier_segments(result: &Value, segments: &[Value]) -> Value {
    if segments.is_empty() {
        return result.clone();
    }
    let add_known = |last: &Value, earlier: Vec<&Value>| {
        let counts: Vec<i64> = std::iter::once(last)
            .chain(earlier)
            .filter_map(token_count)
            .collect();
        if counts.is_empty() {
            last.clone()
        } else {
            json!(counts.iter().sum::<i64>())
        }
    };
    let mut merged = result.clone();
    let usage = &result["usage"];
    let mut total = usage.as_object().cloned().unwrap_or_default();
    for field in [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "output_tokens",
    ] {
        total.insert(
            field.into(),
            add_known(&usage[field], segments.iter().map(|s| &s[field]).collect()),
        );
    }
    let mut details = usage["output_tokens_details"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    details.insert(
        "thinking_tokens".into(),
        add_known(
            &usage["output_tokens_details"]["thinking_tokens"],
            segments
                .iter()
                .map(|s| &s["output_tokens_details"]["thinking_tokens"])
                .collect(),
        ),
    );
    total.insert("output_tokens_details".into(), Value::Object(details));
    merged["usage"] = Value::Object(total);
    merged
}

pub fn turn_token_usage(
    result: Option<&Value>,
    status: &str,
    root_models: &[String],
    ledger: Option<(i64, i64)>,
    has_subagents: bool,
) -> Value {
    let mut observed = Map::new();
    if !root_models.is_empty() {
        observed.insert("models".into(), json!(root_models));
    }
    if result
        .and_then(|result| result["local_command"].as_str())
        .is_some_and(|command| !command.is_empty())
    {
        observed.insert("localCommand".into(), json!(true));
    }
    let empty = json!({});
    let usage = result
        .map(|result| &result["usage"])
        .filter(|usage| usage.is_object())
        .unwrap_or(&empty);
    let uncached = token_count(&usage["input_tokens"]);
    let cached = token_count(&usage["cache_read_input_tokens"]);
    let creation = token_count(&usage["cache_creation_input_tokens"]);
    let output = token_count(&usage["output_tokens"]);
    let thinking = token_count(&usage["output_tokens_details"]["thinking_tokens"]);
    let contribution =
        |raw: &Value, count: Option<i64>| if raw.is_null() { Some(0) } else { count };
    let input = match (
        uncached,
        contribution(&usage["cache_read_input_tokens"], cached),
        contribution(&usage["cache_creation_input_tokens"], creation),
    ) {
        (Some(a), Some(b), Some(c)) => Some(a + b + c),
        _ => None,
    };
    let known = uncached.is_some() || cached.is_some() || creation.is_some() || output.is_some();
    let positive =
        uncached.unwrap_or(0) + cached.unwrap_or(0) + creation.unwrap_or(0) + output.unwrap_or(0)
            > 0;
    let subtype = result.and_then(|result| result["subtype"].as_str());
    if !known || (subtype != Some("success") && !positive) {
        let mut unavailable = Map::new();
        unavailable.insert("usageStatus".into(), json!("unavailable"));
        unavailable.insert("usageScope".into(), json!("main_agent"));
        unavailable.insert("hasSubagents".into(), json!(has_subagents));
        unavailable.extend(observed);
        return schema_order(Value::Object(unavailable));
    }
    let mut usage_out = observed;
    // The result omits subagent and compaction work that the process-wide ledger records.
    if let (Some((ledger_in, ledger_out)), Some(input), Some(output)) = (ledger, input, output)
        && ledger_in >= input
        && ledger_out >= output
    {
        usage_out.insert(
            "otherUsage".into(),
            json!({"inputTokens": ledger_in - input, "outputTokens": ledger_out - output}),
        );
    }
    usage_out.insert("usageScope".into(), json!("main_agent"));
    if let Some(cached) = cached {
        usage_out.insert("cachedInputTokens".into(), json!(cached));
    }
    if let Some(creation) = creation {
        usage_out.insert("cacheCreationTokens".into(), json!(creation));
    }
    if let (Some(thinking), Some(output)) = (thinking, output) {
        usage_out.insert("reasoningTokens".into(), json!(output.min(thinking)));
    }
    usage_out.insert("hasSubagents".into(), json!(has_subagents));
    let billed_valid = [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "output_tokens",
    ]
    .iter()
    .all(|key| usage[*key].is_null() || token_count(&usage[*key]).is_some());
    let complete = status == "completed"
        && subtype == Some("success")
        && uncached.is_some()
        && output.is_some()
        && input.is_some()
        && billed_valid;
    usage_out.insert(
        "usageStatus".into(),
        json!(if complete { "complete" } else { "partial" }),
    );
    if let Some(input) = input {
        usage_out.insert("inputTokens".into(), json!(input));
    }
    if let Some(output) = output {
        usage_out.insert("outputTokens".into(), json!(output));
    }
    schema_order(Value::Object(usage_out))
}

/// `TurnTokenUsage`'s field order, as the event store encodes it.
fn schema_order(usage: Value) -> Value {
    crate::orchestration::commands::reorder(
        usage,
        &[
            "usageScope",
            "cachedInputTokens",
            "cacheCreationTokens",
            "reasoningTokens",
            "hasSubagents",
            "models",
            "localCommand",
            "otherUsage",
            "usageStatus",
            "inputTokens",
            "outputTokens",
        ],
    )
}

/// `mergeClaudeStreamUsage`: message_delta usage is cumulative per message; absent fields keep
/// the message_start values.
fn merge_stream_usage(current: &Value, delta: &Value) -> Value {
    let mut merged = current.clone();
    let pick = |key: &str, fallback: Value| {
        token_count(&delta[key])
            .or_else(|| token_count(&current[key]))
            .map_or(fallback, |count| json!(count))
    };
    merged["iterations"] = if delta["iterations"].is_null() {
        current["iterations"].clone()
    } else {
        delta["iterations"].clone()
    };
    merged["input_tokens"] = pick("input_tokens", json!(0));
    merged["cache_creation_input_tokens"] = pick("cache_creation_input_tokens", Value::Null);
    merged["cache_read_input_tokens"] = pick("cache_read_input_tokens", Value::Null);
    merged["output_tokens"] = pick("output_tokens", json!(0));
    merged
}

pub(crate) fn native_ref(native_id: &str, strength: &str) -> Value {
    json!({"driver": DRIVER, "nativeId": native_id, "strength": strength})
}

fn node_id(native_id: &str) -> String {
    format!("node:provider:{DRIVER}:native-item:{}", ids::enc(native_id))
}

pub(crate) fn turn_item_id(native_id: &str) -> String {
    format!(
        "turn-item:provider:{DRIVER}:native-item:{}",
        ids::enc(native_id)
    )
}

fn message_id(native_id: &str) -> String {
    format!(
        "message:provider:{DRIVER}:native-item:{}",
        ids::enc(native_id)
    )
}

/// `normalizeMcpText`.
pub(crate) fn mcp_text(value: &Value, max: usize) -> Option<String> {
    let text = value
        .as_str()?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!text.is_empty() && text.encode_utf16().count() <= max).then_some(text)
}

/// `normalizeMcpHttpUrl`.
pub(crate) fn mcp_http_url(value: &Value) -> Option<String> {
    let text = value.as_str().filter(|text| text.len() <= 4096)?;
    let url = url::Url::parse(text).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.as_str().len() <= 4096)
        .then(|| url.to_string())
}

/// `mcpToolPresentation` for a Claude tool: `mcp__<server>__<tool>`, with `tool_use_meta`.
pub(crate) fn mcp_tool_presentation(tool_name: Option<&str>, meta: &Value) -> Value {
    let qualified = tool_name.and_then(|name| {
        let rest = name
            .get(..5)
            .filter(|p| p.eq_ignore_ascii_case("mcp__"))
            .map(|_| &name[5..])?;
        let (server, tool) = rest.split_once("__")?;
        (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
    });
    match qualified {
        Some((server, tool)) => mcp_parts_presentation(&json!(server), &json!(tool), meta),
        None => mcp_parts_presentation(&meta["server_display_name"], &json!(tool_name), meta),
    }
}

/// `mcpToolPresentation` of a server and tool named apart; `meta` holds their display names and
/// icons.
pub(crate) fn mcp_parts_presentation(server: &Value, tool: &Value, meta: &Value) -> Value {
    let server = mcp_text(server, 160);
    let tool = mcp_text(tool, 160);
    // T3's own tools present themselves.
    let t3_server = server.as_deref().is_some_and(|server| {
        matches!(
            server.to_lowercase().as_str(),
            "t3-code" | "t3_code" | "t3code" | "t3-code-direct" | "t3_code_direct"
        )
    });
    if t3_server && tool.is_some() {
        return json!({});
    }
    let title = mcp_text(&meta["display_name"], 160).or_else(|| {
        server.as_ref()?;
        mcp_text(&json!(tool.as_ref()?.replace(['_', '-'], " ")), 160)
    });
    let mut presentation = json!({});
    if let Some(title) = &title {
        presentation["title"] = json!(title);
    }
    let Some(server) = server else {
        return presentation;
    };
    let name = mcp_text(&meta["server_display_name"], 160)
        .or_else(|| mcp_text(&json!(server.replace(['_', '-'], " ")), 160))
        .unwrap_or_else(|| server.clone());
    let icon = mcp_http_url(&meta["icon_url"]).map(|url| {
        let mut icon = json!({"_tag": "themed-logo", "logoUrl": url});
        if let Some(dark) = mcp_http_url(&meta["icon_url_dark"]) {
            icon["logoUrlDark"] = json!(dark);
        }
        icon
    });
    let mut source = json!({"key": format!("mcp:{}", server.to_lowercase()), "name": name,
        "kind": "integration"});
    if let Some(icon) = &icon {
        presentation["toolIcon"] = icon.clone();
        source["icon"] = icon.clone();
    }
    presentation["toolSource"] = source;
    presentation
}

/// `isClaudeToolUseContentBlock`: `tool_use`, and the calls Anthropic's API runs itself.
fn is_tool_use(block: &Value) -> bool {
    block["id"].is_string() && block["name"].is_string() && !block["input"].is_null()
}

/// `claudeToolPresentationsFromAssistantMessage`: `tool_use_meta` by tool use id.
fn tool_presentations(frame: &Value) -> HashMap<String, Value> {
    let names: HashMap<&str, String> = frame["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| is_tool_use(block))
        .filter_map(|block| {
            Some((
                block["id"].as_str()?,
                block["name"]
                    .as_str()?
                    .replacen("mcp__claude_ai_", "mcp__", 1),
            ))
        })
        .collect();
    frame["tool_use_meta"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let id = mcp_text(&entry["id"], 512)?;
            let presentation =
                mcp_tool_presentation(names.get(id.as_str()).map(String::as_str), entry);
            Some((id, presentation))
        })
        .collect()
}

impl ClaudeTurn {
    pub fn new(ctx: ClaudeContext) -> Self {
        Self {
            ctx,
            segments: Vec::new(),
            blocks: HashMap::new(),
            counters: HashMap::new(),
            snapshot_text_index: HashMap::new(),
            snapshots: std::collections::HashSet::new(),
            current_message: None,
            tools: HashMap::new(),
            plan_ids: HashMap::new(),
            turn_started_at: now_iso(),
            native_ref_strong: false,
            model: None,
            token_usage: None,
            stream_usage: None,
            root_models: Vec::new(),
            reported_window: None,
            interrupted: false,
            native_message_cursor: None,
            subagents: super::claude_subagents::Registry::default(),
            turn_subagent_tasks: std::collections::HashSet::new(),
            turn_subagent_tool_uses: HashMap::new(),
            ignored_tasks: std::collections::HashSet::new(),
            app_thread: Value::Null,
            run_model_selection: Value::Null,
            continuation: false,
            wants_auto: false,
            provider_thread: Value::Null,
            event_run: None,
            idle_frame: false,
            apps: HashMap::new(),
            settled: false,
            steered_segments: Vec::new(),
            steered_ledger: Some((0, 0)),
            outcome: super::claude_outcome::Outcome::default(),
            cutting_off: false,
            last_reply: None,
            goal_checked: false,
        }
    }

    pub(crate) fn event(&self, kind: &'static str, node: Option<&str>, payload: Value) -> Event {
        Event::new(&self.ctx.thread_id, kind, &now_iso(), payload)
            .run(Some(self.event_run.as_deref().unwrap_or(&self.ctx.run_id)))
            .node(node)
            .driver(Some(DRIVER))
            .instance(Some(&self.ctx.instance_id))
    }

    /// The thread showing an open command, whose live output can be followed.
    pub(crate) fn command_thread(&self, tool_use_id: &str) -> Option<String> {
        let tool = self.tools.get(tool_use_id)?;
        (!tool.completed && classify(&tool.name).0 == "command_execution").then(|| {
            tool.child
                .as_ref()
                .map_or_else(|| self.ctx.thread_id.clone(), |(thread, _)| thread.clone())
        })
    }

    pub(crate) fn runs_in_subagent(&self, tool_use_id: &str) -> bool {
        self.tools
            .get(tool_use_id)
            .is_some_and(|tool| tool.child.is_some())
    }

    pub fn provider_turn(&self) -> Value {
        let mut turn = json!({
            "id": self.ctx.provider_turn_id(),
            "providerThreadId": self.ctx.provider_thread_id,
            "nodeId": self.ctx.root_node_id,
            "runAttemptId": self.ctx.attempt_id,
            "nativeTurnRef": native_ref(&self.ctx.native_turn_id(),
                if self.native_ref_strong { "strong" } else { "weak" }),
            "ordinal": self.ctx.provider_turn_ordinal,
            "status": "running",
            "startedAt": self.turn_started_at,
            "completedAt": null,
        });
        if let Some(model) = &self.model {
            turn["model"] = json!(model);
        }
        if let Some(usage) = &self.token_usage {
            turn["tokenUsage"] = usage.clone();
        }
        turn
    }

    fn turn_event(&self, payload: Value) -> Event {
        self.event(
            "provider-turn.updated",
            Some(&self.ctx.root_node_id),
            payload,
        )
    }

    /// The running provider turn once the prompt is handed to Claude.
    pub fn started_event(&self) -> Event {
        self.turn_event(self.provider_turn())
    }

    pub fn has_dirty_text(&self) -> bool {
        self.segments.iter().any(|s| s.dirty && !s.completed)
    }

    fn segment_key(&mut self, message_id: &str, kind: TextKind) -> String {
        let label = match kind {
            TextKind::Text => "text",
            TextKind::Thinking => "thinking",
        };
        let counter = self
            .counters
            .entry((message_id.to_owned(), label))
            .or_insert(0);
        let key = format!("{message_id}:{label}:{counter}");
        *counter += 1;
        key
    }

    fn open_segment(&mut self, message_id: &str, kind: TextKind) -> String {
        let key = self.segment_key(message_id, kind);
        self.segments.push(Segment {
            key: key.clone(),
            kind,
            message_id: message_id.to_owned(),
            started_at: now_iso(),
            text: String::new(),
            dirty: false,
            completed: false,
        });
        key
    }

    /// Routes one stream-json message, replaying the subagent frames its task releases
    /// (`routeSdkMessage`).
    pub fn on_message(&mut self, message: &Value) -> Vec<Event> {
        self.subagents.note_nested(message);
        // The next tool round's request carries every notice held so far.
        if !self.settled
            && message["type"] == "user"
            && message["parent_tool_use_id"].is_null()
            && message["message"]["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_result"))
        {
            let turn_id = self.ctx.provider_turn_id();
            self.subagents.roster.round_carries_held(&turn_id);
        }
        let mut events = Vec::new();
        if message["subtype"] != "task_started" {
            for held in self.subagents.take_releasable(message) {
                events.extend(self.on_frame(&held, true));
            }
        }
        events.extend(self.on_frame(message, false));
        for held in self.subagents.take_releasable(message) {
            events.extend(self.on_frame(&held, true));
        }
        events
    }

    /// A subagent's frames belong to the run that launched it. Once that run has ended and its
    /// last subagent settled, its ingestion is over (`shouldStopProviderEventIngestion`) and
    /// what the subagent still sends is not recorded.
    fn on_frame(&mut self, message: &Value, replayed: bool) -> Vec<Event> {
        let owner = self
            .subagents
            .owner_run(message, self.subagent_by_tool_use_of(message))
            .filter(|run| *run != self.ctx.run_id || self.settled);
        if let Some(run) = &owner
            && self.subagents.closed_runs.contains(run)
        {
            return Vec::new();
        }
        let previous = std::mem::replace(&mut self.event_run, owner);
        let events = self.route_frame(message, replayed);
        self.event_run = previous;
        events
    }

    fn subagent_by_tool_use_of(&self, message: &Value) -> Option<String> {
        let parent = message["parent_tool_use_id"].as_str()?;
        self.subagent_by_tool_use(parent)
            .and_then(|subagent| subagent.task["runId"].as_str().map(str::to_owned))
    }

    fn route_frame(&mut self, message: &Value, replayed: bool) -> Vec<Event> {
        if message["type"] == super::claude_transcripts::EFFORT_FRAME {
            return self.on_followed_effort(message);
        }
        if message["type"] == super::claude_transcripts::TRANSCRIPT_FRAME {
            return self.on_transcript_frame(message);
        }
        if !self.settled {
            let mut events = self.on_continuation_sign(message);
            if let Some(condition) = self.on_condition(message) {
                events.extend(condition);
                return events;
            }
            if !events.is_empty() {
                events.extend(self.ingest_frame(message, replayed));
                return events;
            }
        }
        self.ingest_frame(message, replayed)
    }

    fn ingest_frame(&mut self, message: &Value, replayed: bool) -> Vec<Event> {
        if message["type"] == "system" {
            match message["subtype"].as_str() {
                Some("background_tasks_changed") => return self.on_roster_frame(message),
                Some("task_progress") => return self.on_task_frame(message),
                Some("task_started") => {
                    let mut events = self.on_task_frame(message);
                    events.extend(self.on_roster_frame(message));
                    return events;
                }
                Some("task_notification") => {
                    let task_id = message["task_id"].as_str().unwrap_or_default();
                    let background = self.subagents.roster.known_opaque(task_id);
                    let mut events = Vec::new();
                    if !background {
                        events.extend(self.on_task_frame(message));
                    } else if !self.continuation {
                        let report = self.subagents.roster.wake_report(message);
                        self.subagents.wake.record(task_id, report);
                    }
                    events.extend(self.on_roster_frame(message));
                    if background {
                        self.subagents.roster.clear_tombstone(task_id);
                    }
                    return events;
                }
                _ => {}
            }
        }
        if let Some(parent) = message["parent_tool_use_id"].as_str()
            && matches!(message["type"].as_str(), Some("assistant" | "user"))
        {
            let mut events = Vec::new();
            if message["type"] == "assistant" && !replayed {
                events.extend(self.on_subagent_model(parent, message["message"]["model"].as_str()));
            }
            if self.hold_subagent_frame(parent, message) {
                return events;
            }
            events.extend(self.on_subagent_frame(parent, message));
            return events;
        }
        match message["type"].as_str() {
            Some("stream_event") if message["parent_tool_use_id"].is_null() => {
                self.on_stream_event(&message["event"])
            }
            Some("assistant") if message["parent_tool_use_id"].is_null() => {
                // Subagent uuids exist only in the sidechain transcript, so resume cannot target them.
                if let Some(uuid) = message["uuid"].as_str() {
                    self.native_message_cursor = Some(uuid.to_owned());
                }
                self.note_assistant_error(message);
                let mut events = if message["message"]["model"] == "<synthetic>" {
                    Vec::new()
                } else {
                    self.retry_recovered()
                };
                let text = root_text(&message["message"]);
                if self.is_command_echo(message, &text) {
                    return events;
                }
                let presentations = tool_presentations(message);
                events.extend(self.on_assistant(
                    &message["message"],
                    message["uuid"].as_str(),
                    &presentations,
                ));
                // Tools Anthropic's API runs report in the reply itself.
                events.extend(self.on_results(message));
                events
            }
            Some("user") if message["parent_tool_use_id"].is_null() => self.on_results(message),
            _ => Vec::new(),
        }
    }

    /// A frame a subagent streamed: its tool calls, their results, its thinking and reply.
    fn on_subagent_frame(&mut self, parent: &str, message: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        for (id, tool) in child_tools(message, &now_iso()) {
            if tool.name == "Agent" {
                self.remember_launch(&id, &tool.input, Some(parent));
            } else {
                events.extend(self.start_child_tool(parent, &id, tool));
            }
        }
        for (block, output) in result_entries(message) {
            let id = block["tool_use_id"].as_str().unwrap_or_default();
            // A foreground fork's stream opens with a placeholder result for its own launch.
            if id == parent {
                continue;
            }
            let is_error = is_result_error(&block);
            events.extend(self.workflow_launched(id, output.value().as_ref()));
            if !self.subagents.tool_calls.contains_key(id) {
                if let Some(settled) =
                    self.settle_subagent_call(id, is_error, output.value().as_ref())
                {
                    events.extend(settled);
                    continue;
                }
                let tool = Tool::unannounced(&block, &now_iso());
                events.extend(self.start_child_tool(parent, id, tool));
            }
            let Some(mut tool) = self.subagents.tool_calls.remove(id) else {
                continue;
            };
            tool.completed = true;
            let stopped = self.denied_by_stop(message, &block);
            let status = settle_tool(&mut tool, message, &block, output, stopped);
            events.extend(self.tool_artifacts(id, &tool, &status));
            events.extend(self.task_list(&tool, &block));
        }
        if message["type"] == "assistant" {
            events.extend(self.on_subagent_assistant(parent, message));
        }
        events
    }

    fn on_stream_event(&mut self, event: &Value) -> Vec<Event> {
        match event["type"].as_str() {
            Some("message_start") => {
                let id = event["message"]["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let usage = if event["message"]["usage"].is_object() {
                    event["message"]["usage"].clone()
                } else {
                    json!({})
                };
                self.current_message = Some(id.clone());
                self.stream_usage = Some(StreamUsage {
                    message_id: id,
                    usage: usage.clone(),
                    requested_at: Some(std::time::SystemTime::now()),
                });
                let mut events = self.retry_recovered();
                events.extend(self.context_usage(&usage));
                events
            }
            Some("message_delta") if !event["usage"].is_null() => {
                let Some(stream) = self.stream_usage.as_mut() else {
                    return Vec::new();
                };
                stream.usage = merge_stream_usage(&stream.usage, &event["usage"]);
                let usage = stream.usage.clone();
                self.context_usage(&usage)
            }
            Some("content_block_start") => {
                let Some(message_id) = self.current_message.clone() else {
                    return Vec::new();
                };
                let kind = match event["content_block"]["type"].as_str() {
                    Some("text") => TextKind::Text,
                    Some("thinking") => TextKind::Thinking,
                    _ => return Vec::new(),
                };
                let key = self.open_segment(&message_id, kind);
                let index = event["index"].as_i64().unwrap_or(0);
                self.blocks.insert((message_id, index), key);
                Vec::new()
            }
            Some("content_block_delta") => {
                let Some(message_id) = self.current_message.clone() else {
                    return Vec::new();
                };
                let index = event["index"].as_i64().unwrap_or(0);
                let delta = &event["delta"];
                let text = delta["text"]
                    .as_str()
                    .or_else(|| delta["thinking"].as_str())
                    .unwrap_or_default();
                if let Some(key) = self.blocks.get(&(message_id, index)).cloned()
                    && let Some(segment) = self.segments.iter_mut().find(|s| s.key == key)
                    && !text.is_empty()
                {
                    segment.text.push_str(text);
                    segment.dirty = true;
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// `claudeProviderTurnTokenUsage`.
    fn usage_snapshot(&self, usage: &Value, requested_at: Option<std::time::SystemTime>) -> Value {
        // After an advisor call, the response totals can count the same context twice.
        let sample = usage["iterations"]
            .as_array()
            .and_then(|iterations| iterations.iter().rev().find(|i| i["type"] == "message"))
            .unwrap_or(usage);
        let input = message_input_tokens(sample);
        let output = token_count(&sample["output_tokens"]).unwrap_or(0);
        let max_tokens = self.ctx.context_window.or(self.reported_window);
        let mut snapshot = json!({
            "usedTokens": input + output,
            "maxTokens": max_tokens,
            "inputTokens": input,
            "cachedInputTokens": token_count(&sample["cache_read_input_tokens"]).unwrap_or(0),
            "outputTokens": output,
            "reasoningOutputTokens": 0,
        });
        let creation = &usage["cache_creation"];
        let ttl_ms: Option<u64> = if creation["ephemeral_1h_input_tokens"]
            .as_f64()
            .unwrap_or(0.0)
            > 0.0
        {
            Some(3_600_000)
        } else if creation["ephemeral_5m_input_tokens"]
            .as_f64()
            .unwrap_or(0.0)
            > 0.0
        {
            Some(300_000)
        } else {
            None
        };
        if let Some(ttl) = ttl_ms {
            snapshot["promptCacheTtlMs"] = json!(ttl);
        }
        if let Some(threshold) = auto_compact_threshold(self.ctx.auto_compact_window, max_tokens) {
            snapshot["autoCompactThreshold"] = json!(threshold);
        }
        if let Some(ttl) = ttl_ms {
            // The cache lifetime starts with the request, not when its response ends.
            if let Some(at) = requested_at {
                let expires = at + std::time::Duration::from_millis(ttl);
                let ms = expires
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| since.as_millis() as i64);
                snapshot["promptCacheExpiresAt"] = json!(crate::time::format_iso(ms));
            }
        }
        snapshot["updatedAt"] = json!(now_iso());
        snapshot
    }

    /// `emitContextUsage`: usage without input is a placeholder, not a context measurement.
    fn context_usage(&mut self, usage: &Value) -> Vec<Event> {
        let requested_at = self
            .stream_usage
            .as_ref()
            .and_then(|stream| stream.requested_at);
        let snapshot = self.usage_snapshot(usage, requested_at);
        if snapshot["inputTokens"].as_i64().unwrap_or(0) <= 0 {
            return Vec::new();
        }
        self.outcome.compaction_tokens = None;
        self.native_ref_strong = true;
        self.token_usage = Some(snapshot);
        vec![self.turn_event(self.provider_turn())]
    }

    /// The context size a compaction left (`emitContextUsage` with a count).
    pub(crate) fn compacted_usage(&mut self, tokens: i64) -> Vec<Event> {
        self.native_ref_strong = true;
        let max_tokens = self.ctx.context_window.or(self.reported_window);
        let mut usage = json!({"usedTokens": tokens, "maxTokens": max_tokens});
        if let Some(threshold) = auto_compact_threshold(self.ctx.auto_compact_window, max_tokens) {
            usage["autoCompactThreshold"] = json!(threshold);
        }
        usage["updatedAt"] = json!(now_iso());
        self.token_usage = Some(usage);
        vec![self.turn_event(self.provider_turn())]
    }

    /// The usage streamed before a compaction no longer measures the context.
    pub(crate) fn forget_stream_usage(&mut self) {
        if let Some(stream) = &mut self.stream_usage {
            stream.usage = Value::Null;
        }
    }

    fn on_assistant(
        &mut self,
        message: &Value,
        uuid: Option<&str>,
        presentations: &HashMap<String, Value>,
    ) -> Vec<Event> {
        let message_id = message["id"].as_str().unwrap_or_default().to_owned();
        let mut events = Vec::new();
        // Token usage and model ride on every assistant message, reported before its content.
        if let Some(model) = message["model"].as_str().filter(|m| *m != "<synthetic>") {
            let slug = reported_model_slug(model);
            if !self.root_models.contains(&slug) {
                self.root_models.push(slug.clone());
            }
            self.model = Some(slug);
        }
        // A repeated snapshot frame must not re-emit its text.
        let fresh = uuid.is_none_or(|uuid| self.snapshots.insert(uuid.to_owned()));
        // Snapshot text the stream did not deliver; all of it when none streamed, under the
        // snapshot's uuid (`unstreamedSnapshotText`, `assistantTextFromSdkMessage`).
        let mut unstreamed = Vec::new();
        let mut streamed_any = false;
        // The snapshot's blocks complete before its usage is read; its tool calls start after.
        self.last_reply = None;
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") if fresh => {
                    let index = self
                        .snapshot_text_index
                        .entry(message_id.clone())
                        .or_insert(0);
                    let key = format!("{message_id}:text:{index}");
                    *index += 1;
                    let text = block["text"].as_str().unwrap_or_default().to_owned();
                    if !self.segments.iter().any(|s| s.key == key) {
                        unstreamed.push(text);
                        continue;
                    }
                    streamed_any = true;
                    if text.is_empty() {
                        continue;
                    }
                    events.extend(self.write_segment(&key, true, Some(text)));
                    self.last_reply = Some(key);
                }
                Some("thinking") => {
                    let kind = TextKind::Thinking;
                    let text = block["text"]
                        .as_str()
                        .or_else(|| block["thinking"].as_str())
                        .unwrap_or_default()
                        .to_owned();
                    let key = self
                        .segments
                        .iter()
                        .find(|s| s.message_id == message_id && s.kind == kind && !s.completed)
                        .map(|s| s.key.clone())
                        .unwrap_or_else(|| self.open_segment(&message_id, kind));
                    let Some(segment) = self.segments.iter_mut().find(|s| s.key == key) else {
                        continue;
                    };
                    let text = if text.is_empty() {
                        segment.text.clone()
                    } else {
                        text
                    };
                    // Empty thinking (the default display) gets no item (`emitEmpty: false`).
                    if text.is_empty() {
                        segment.completed = true;
                        segment.dirty = false;
                        continue;
                    }
                    events.extend(self.write_segment(&key, true, Some(text)));
                }
                _ => {}
            }
        }
        // CLI-generated <synthetic> frames report zero usage, not context usage.
        if message["usage"].is_object() && message["model"] != "<synthetic>" {
            let snapshot = &message["usage"];
            match self.stream_usage.as_mut() {
                Some(stream) if stream.message_id == message_id => {
                    if !stream.usage.is_null()
                        && message_input_tokens(&stream.usage) <= 0
                        && message_input_tokens(snapshot) > 0
                    {
                        let output = token_count(&snapshot["output_tokens"])
                            .unwrap_or(0)
                            .max(token_count(&stream.usage["output_tokens"]).unwrap_or(0));
                        let mut usage = snapshot.clone();
                        usage["output_tokens"] = json!(output);
                        stream.usage = usage.clone();
                        events.extend(self.context_usage(&usage));
                    }
                }
                _ => {
                    // An assistant snapshot arrives after generation: the cache expiry is unknown.
                    self.stream_usage = Some(StreamUsage {
                        message_id: message_id.clone(),
                        usage: snapshot.clone(),
                        requested_at: None,
                    });
                    events.extend(self.context_usage(snapshot));
                }
            }
        }
        for block in message["content"].as_array().into_iter().flatten() {
            if !is_tool_use(block) {
                continue;
            }
            events.extend(self.close_text_segments());
            let id = block["id"].as_str().unwrap_or_default().to_owned();
            let name = block["name"].as_str().unwrap_or_default().to_owned();
            // `Agent` calls project as subagent rows, never as tool calls.
            if name == "Agent" {
                self.remember_launch(&id, &block["input"], None);
                continue;
            }
            let presentation = presentations.get(&id).cloned().unwrap_or_else(|| {
                mcp_tool_presentation(
                    Some(&name.replacen("mcp__claude_ai_", "mcp__", 1)),
                    &Value::Null,
                )
            });
            // A permission request can start the call before its frame names and draws it.
            if let Some(started) = self.tools.get_mut(&id).filter(|tool| !tool.completed) {
                if started.presentation.is_null() {
                    started.presentation = presentation;
                    events.extend(self.tool_events(&id, "running"));
                }
                continue;
            }
            if name == "TodoWrite" {
                let steps = todo_steps(&block["input"]);
                events.extend(self.plan_projection(&id, "todo_list", steps, ""));
            }
            let tool = Tool {
                name,
                input: block["input"].clone(),
                started_at: now_iso(),
                completed: false,
                presentation,
                output: ToolOutput::default(),
                non_execution_kind: None,
                child: None,
            };
            self.tools.insert(id.clone(), tool);
            events.extend(self.tool_events(&id, "running"));
        }
        let text = if streamed_any {
            unstreamed.concat()
        } else {
            message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|block| block["type"] == "text")
                .filter_map(|block| block["text"].as_str())
                .collect::<String>()
        };
        if let Some(uuid) = uuid
            && fresh
            && !text.is_empty()
            && (streamed_any || !unstreamed.is_empty())
        {
            self.segments.push(Segment {
                key: uuid.to_owned(),
                kind: TextKind::Text,
                message_id: message_id.clone(),
                started_at: now_iso(),
                text: String::new(),
                dirty: false,
                completed: false,
            });
            events.extend(self.write_segment(uuid, true, Some(text)));
            self.last_reply = Some(uuid.to_owned());
        }
        events
    }

    /// The last reply again, as the run's answer so far or cut off (`publishAssistantArtifacts`).
    fn republish_reply(&mut self, cut_off: bool) -> Vec<Event> {
        let Some(key) = (if cut_off {
            self.last_reply.take()
        } else {
            self.last_reply.clone()
        }) else {
            return Vec::new();
        };
        let cutting_off = std::mem::replace(&mut self.cutting_off, cut_off);
        let mut events = self.write_segment(&key, true, None);
        self.cutting_off = cutting_off;
        if !cut_off && let Some(item) = events.last_mut() {
            item.payload["phase"] = json!("final_answer");
        }
        events
    }

    /// Claude ended its native turn on this reply; the run goes on only for a steer.
    pub(crate) fn answer_so_far(&mut self) -> Vec<Event> {
        self.republish_reply(false)
    }

    /// Starts the call a permission request names, before its assistant frame arrives.
    fn start_requested_tool(&mut self, id: &str, request: &Value) -> Vec<Event> {
        let name = request["tool_name"].as_str().unwrap_or_default();
        if name == "Agent" || self.tools.contains_key(id) {
            if name == "Agent" {
                self.remember_launch(id, &request["input"], None);
            }
            return Vec::new();
        }
        if self.subagents.tool_calls.contains_key(id) {
            return Vec::new();
        }
        let tool = Tool {
            name: name.to_owned(),
            input: request["input"].clone(),
            started_at: now_iso(),
            completed: false,
            presentation: Value::Null,
            output: ToolOutput::default(),
            non_execution_kind: None,
            child: None,
        };
        self.tools.insert(id.to_owned(), tool);
        self.tool_events(id, "running")
    }

    /// The call a permission request is about, for requests that show no card.
    pub(crate) fn on_requested_tool(&mut self, request: &Value) -> Vec<Event> {
        let mut events = self.close_text_segments();
        let id = request["tool_use_id"].as_str().unwrap_or_default();
        events.extend(self.start_requested_tool(id, request));
        events
    }

    /// Stop denies the calls it cuts short; a real error can still arrive after it.
    fn denied_by_stop(&self, frame: &Value, block: &Value) -> bool {
        let id = block["tool_use_id"].as_str().unwrap_or_default();
        self.interrupted && non_execution_kind(frame, id).as_deref() == Some("user-rejected")
    }

    /// The MCP calls a root frame settles, which may show an app.
    pub(crate) fn app_calls(&self, frame: &Value) -> Vec<(String, String)> {
        if frame["type"] != "user" || !frame["parent_tool_use_id"].is_null() {
            return Vec::new();
        }
        result_entries(frame)
            .into_iter()
            .filter(|(block, _)| !is_result_error(block))
            .filter_map(|(block, _)| {
                let id = block["tool_use_id"].as_str()?;
                let name = &self.tools.get(id)?.name;
                (name.starts_with("mcp__") && !name.starts_with("mcp__t3-code__"))
                    .then(|| (id.to_owned(), name.clone()))
            })
            .collect()
    }

    /// The tool results a root frame carries.
    fn on_results(&mut self, frame: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        for (block, output) in result_entries(frame) {
            let id = block["tool_use_id"].as_str().unwrap_or_default();
            events.extend(self.workflow_launched(id, output.value().as_ref()));
            if !self.tools.contains_key(id) {
                if let Some(settled) =
                    self.settle_subagent_call(id, is_result_error(&block), output.value().as_ref())
                {
                    events.extend(settled);
                    continue;
                }
                self.tools
                    .insert(id.to_owned(), Tool::unannounced(&block, &now_iso()));
                events.extend(self.tool_events(id, "running"));
            }
            let Some(mut tool) = self.tools.get(id).cloned() else {
                continue;
            };
            let stopped = self.denied_by_stop(frame, &block);
            let value = output.value();
            let status = settle_tool(&mut tool, frame, &block, output, stopped);
            if let Some(reference) = self.apps.remove(id) {
                let result = super::mcp_app::claude_call_result(value.as_ref());
                tool.output = ToolOutput::structured(super::mcp_app::output(reference, result));
            }
            self.tools.insert(id.to_owned(), tool.clone());
            events.extend(self.tool_events(id, &status));
            events.extend(self.task_list(&tool, &block));
        }
        events
    }

    /// A task tool's change to the turn's todo list. Failed or never-run calls changed nothing.
    fn task_list(&mut self, tool: &Tool, block: &Value) -> Vec<Event> {
        if tool.non_execution_kind.is_some() || is_result_error(block) {
            return Vec::new();
        }
        let output = tool.output.value();
        let steps = self
            .ctx
            .tasks
            .settle(&tool.name, &tool.input, output.as_ref());
        let Some(steps) = steps else {
            return Vec::new();
        };
        let item = format!("claude-tasks:{}", self.ctx.provider_turn_id());
        self.plan_projection(&item, "todo_list", steps, "")
    }

    fn tool_events(&mut self, id: &str, status: &str) -> Vec<Event> {
        let Some(tool) = self.tools.get_mut(id) else {
            return Vec::new();
        };
        tool.completed = status != "running";
        let tool = tool.clone();
        self.tool_artifacts(id, &tool, status)
    }

    /// `buildToolCallArtifacts`: a root call runs on the turn; a subagent's on its child thread.
    pub(crate) fn tool_artifacts(&self, id: &str, tool: &Tool, status: &str) -> Vec<Event> {
        self.tool_artifacts_at(id, tool, status, &now_iso())
    }

    pub(crate) fn tool_artifacts_at(
        &self,
        id: &str,
        tool: &Tool,
        status: &str,
        now: &str,
    ) -> Vec<Event> {
        let done = status != "running";
        let (item_type, _) = classify(&tool.name);
        let completed_at = if done { json!(now) } else { Value::Null };
        let node_id = node_id(id);
        let (thread_id, run_id, root_node_id, provider_thread_id, provider_turn_id) =
            match &tool.child {
                Some((thread, root)) => (
                    thread.clone(),
                    Value::Null,
                    root.clone(),
                    Value::Null,
                    Value::Null,
                ),
                None => (
                    self.ctx.thread_id.clone(),
                    json!(self.ctx.run_id),
                    self.ctx.root_node_id.clone(),
                    json!(self.ctx.provider_thread_id),
                    json!(self.ctx.provider_turn_id()),
                ),
            };
        let node = json!({
            "id": node_id,
            "threadId": thread_id,
            "runId": run_id,
            "parentNodeId": root_node_id,
            "rootNodeId": root_node_id,
            "kind": "tool_call",
            "status": status,
            "countsForRun": false,
            "providerThreadId": provider_thread_id,
            "providerTurnId": provider_turn_id,
            "nativeItemRef": native_ref(id, "strong"),
            "runtimeRequestId": null,
            "checkpointScopeId": null,
            "startedAt": tool.started_at,
            "completedAt": completed_at,
        });
        let input = &tool.input;
        let title = claude_tools::title(&tool.name, input)
            .or_else(|| tool.presentation["title"].as_str().map(str::to_owned));
        let mut item = json!({
            "id": turn_item_id(id),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": node_id,
            "providerThreadId": provider_thread_id,
            "providerTurnId": provider_turn_id,
            "nativeItemRef": native_ref(id, "strong"),
            "parentItemId": null,
            "ordinal": 0,
            "status": status,
            "title": title,
            "startedAt": tool.started_at,
            "completedAt": completed_at,
            "updatedAt": now,
        });
        if let Some(kind) = &tool.non_execution_kind {
            item["toolNonExecutionKind"] = json!(kind);
        }
        match item_type {
            "command_execution" => {
                item["type"] = json!("command_execution");
                item["input"] = json!(claude_tools::command_input(&tool.name, input));
                let output = tool.output.command_text();
                if !output.is_empty() {
                    item["output"] = json!(output);
                }
            }
            "file_change" => {
                item["type"] = json!("file_change");
                item["fileName"] = json!(claude_tools::file_name(&tool.name, input));
                let output = tool.output.file_change_text();
                if !output.is_empty() {
                    item["diffStr"] = json!(output);
                }
            }
            "web_search" => {
                item["type"] = json!("web_search");
                let value = tool.output.value();
                // `WebSearchOutput` from the SDK; anything else carries no structured results.
                let search = value.as_ref().filter(|value| {
                    value["query"].is_string()
                        && value["results"].is_array()
                        && value["durationSeconds"].is_number()
                });
                let pattern = claude_tools::first_field(input, &["query", "url", "pattern"])
                    .or_else(|| search.and_then(|value| value["query"].as_str()))
                    .filter(|pattern| !pattern.trim().is_empty());
                if let Some(pattern) = pattern {
                    item["patterns"] = json!([pattern]);
                }
                let results: Vec<Value> = search
                    .and_then(|value| value["results"].as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|result| result["content"].as_array())
                    .flatten()
                    .map(|content| json!({"title": content["title"], "url": content["url"]}))
                    .collect();
                let text = tool.output.text();
                if !results.is_empty() {
                    item["results"] = json!(results);
                } else if (claude_tools::normalized_name(&tool.name) == "webfetch"
                    || status == "failed")
                    && !text.trim().is_empty()
                {
                    let mut result = Map::new();
                    if let Some(url) = claude_tools::first_field(input, &["url"]) {
                        result.insert("url".into(), json!(url));
                    }
                    result.insert(
                        "snippet".into(),
                        json!(claude_tools::utf16_prefix(&text, 8_000)),
                    );
                    item["results"] = json!([result]);
                }
            }
            _ => {
                item["type"] = json!("dynamic_tool");
                for key in ["toolIcon", "toolSource"] {
                    if !tool.presentation[key].is_null() {
                        item[key] = tool.presentation[key].clone();
                    }
                }
                item["toolName"] = json!(tool.name);
                if let Some(path) = claude_tools::viewed_image(&tool.name, input) {
                    item["viewedImagePath"] = json!(path);
                }
                item["input"] = input.clone();
                if let Some(output) = tool.output.value() {
                    item["output"] = output;
                }
            }
        }
        let on_thread = |mut event: Event| {
            event.thread_id.clone_from(&thread_id);
            event
        };
        vec![
            on_thread(self.event("node.updated", Some(&node_id), node)),
            on_thread(self.event("turn-item.updated", Some(&node_id), item)),
        ]
    }

    pub fn flush_text(&mut self) -> Vec<Event> {
        // Stopped text is written once, cut off, when the turn settles.
        if self.interrupted {
            return Vec::new();
        }
        let dirty: Vec<String> = self
            .segments
            .iter()
            .filter(|s| s.dirty && !s.completed)
            .map(|s| s.key.clone())
            .collect();
        dirty
            .into_iter()
            .flat_map(|key| self.write_segment(&key, false, None))
            .collect()
    }

    fn close_text_segments(&mut self) -> Vec<Event> {
        let open: Vec<String> = self
            .segments
            .iter()
            .filter(|s| !s.completed && !s.text.is_empty())
            .map(|s| s.key.clone())
            .collect();
        open.into_iter()
            .flat_map(|key| self.write_segment(&key, true, None))
            .collect()
    }

    fn write_segment(&mut self, key: &str, completed: bool, text: Option<String>) -> Vec<Event> {
        let cut_off = completed && self.cutting_off;
        let Some(segment) = self.segments.iter_mut().find(|s| s.key == key) else {
            return Vec::new();
        };
        if let Some(text) = text {
            segment.text = text;
        }
        segment.dirty = false;
        segment.completed = completed;
        let kind = segment.kind;
        if kind == TextKind::Text {
            self.outcome.emitted = true;
        }
        let started_at = segment.started_at.clone();
        let text = segment.text.clone();
        let now = now_iso();
        // Stopped text keeps what streamed (`cutOffStreamedText`).
        let status = if cut_off {
            "interrupted"
        } else if completed {
            "completed"
        } else {
            "running"
        };
        let completed_at = if completed { json!(now) } else { Value::Null };
        let item_id = turn_item_id(key);
        match kind {
            TextKind::Thinking => {
                // Thinking shows on the run's root node; it has no node of its own.
                let item = json!({
                    "id": item_id,
                    "threadId": self.ctx.thread_id,
                    "runId": self.ctx.run_id,
                    "nodeId": self.ctx.root_node_id,
                    "providerThreadId": self.ctx.provider_thread_id,
                    "providerTurnId": self.ctx.provider_turn_id(),
                    "nativeItemRef": native_ref(key, "strong"),
                    "parentItemId": null,
                    "ordinal": 0,
                    "status": status,
                    "title": "Thinking",
                    "startedAt": started_at,
                    "completedAt": completed_at,
                    "updatedAt": now,
                    "type": "reasoning",
                    "text": text,
                    "streaming": !completed,
                });
                vec![self.event("turn-item.updated", Some(&self.ctx.root_node_id), item)]
            }
            TextKind::Text => {
                let node_id = node_id(key);
                let message_id = message_id(key);
                let node = json!({
                    "id": node_id,
                    "threadId": self.ctx.thread_id,
                    "runId": self.ctx.run_id,
                    "parentNodeId": self.ctx.root_node_id,
                    "rootNodeId": self.ctx.root_node_id,
                    "kind": "assistant_message",
                    "status": status,
                    "countsForRun": false,
                    "providerThreadId": self.ctx.provider_thread_id,
                    "providerTurnId": self.ctx.provider_turn_id(),
                    "nativeItemRef": native_ref(key, "strong"),
                    "runtimeRequestId": null,
                    "checkpointScopeId": null,
                    "startedAt": started_at,
                    "completedAt": completed_at,
                });
                let message = json!({
                    "createdBy": "agent",
                    "creationSource": "provider",
                    "id": message_id,
                    "threadId": self.ctx.thread_id,
                    "runId": self.ctx.run_id,
                    "nodeId": node_id,
                    "role": "assistant",
                    "text": text,
                    "attachments": [],
                    "streaming": !completed,
                    "createdAt": started_at,
                    "updatedAt": now,
                });
                let item = json!({
                    "id": item_id,
                    "threadId": self.ctx.thread_id,
                    "runId": self.ctx.run_id,
                    "nodeId": node_id,
                    "providerThreadId": self.ctx.provider_thread_id,
                    "providerTurnId": self.ctx.provider_turn_id(),
                    "nativeItemRef": native_ref(key, "strong"),
                    "parentItemId": null,
                    "ordinal": 0,
                    "status": status,
                    "title": null,
                    "startedAt": started_at,
                    "completedAt": completed_at,
                    "updatedAt": now,
                    "type": "assistant_message",
                    "messageId": message_id,
                    "text": text,
                    "streaming": !completed,
                });
                vec![
                    self.event("node.updated", Some(&node_id), node),
                    self.event("message.updated", Some(&node_id), message),
                    self.event("turn-item.updated", Some(&node_id), item),
                ]
            }
        }
    }

    /// `can_use_tool`: an approval card for the tool call.
    pub fn begin_approval(
        &mut self,
        control_id: &str,
        request: &Value,
        bypass: bool,
    ) -> (Pending, Vec<Event>) {
        let tool_use_id = request["tool_use_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let tool_name = request["tool_name"].as_str().unwrap_or_default();
        let input = request["input"].clone();
        let (_, kind) = classify(tool_name);
        let mut events = self.close_text_segments();
        events.extend(self.start_requested_tool(&tool_use_id, request));
        // The user approves the command itself; Claude's title only summarizes it.
        let prompt = input["command"]
            .as_str()
            .filter(|command| !command.trim().is_empty())
            .or_else(|| request["title"].as_str())
            .or_else(|| request["description"].as_str())
            .or_else(|| request["decision_reason"].as_str())
            .map_or_else(
                || claude_tools::summarize_request(tool_name, &input),
                str::to_owned,
            );
        let mut extra = Map::new();
        let reason = claude_tools::plain_reason(request);
        if !reason.is_empty() && reason != prompt {
            extra.insert("reason".into(), json!(reason));
        }
        extra.insert("prompt".into(), json!(prompt));
        if bypass {
            // Bypass allows all it can, so an ask that still arrives is one it refused.
            let cause = if request["matched_ask_rule"].is_object() {
                "ask_rule"
            } else {
                "provider_check"
            };
            extra.insert("fullAccessOverride".into(), json!(cause));
        }
        if request["suppress_always_allow_rule"] == true {
            extra.insert(
                "options".into(),
                json!([{"decision": "decline", "label": "Decline"},
                    {"decision": "accept", "label": "Approve"}]),
            );
        }
        let (pending, card) = self.open_card(Card {
            control_id,
            native_id: &tool_use_id,
            kind,
            feedback: true,
            fields: extra,
            input,
            reply: Reply::Tool,
            request,
        });
        events.extend(card);
        (pending, events)
    }

    /// `AskUserQuestion`: a structured question card, answered through the call's own input.
    pub fn begin_user_input(&mut self, control_id: &str, request: &Value) -> (Pending, Vec<Event>) {
        let tool_use_id = request["tool_use_id"].as_str().unwrap_or_default();
        let mut events = self.close_text_segments();
        events.extend(self.start_requested_tool(tool_use_id, request));
        let (pending, card) = self.open_card(Card {
            control_id,
            native_id: tool_use_id,
            kind: "user_input",
            feedback: false,
            fields: questions_field(&request["input"]),
            input: request["input"].clone(),
            reply: Reply::Questions,
            request,
        });
        events.extend(card);
        (pending, events)
    }

    /// `onUserDialog`: a large old session asks whether to compact before it goes on. It is no
    /// tool call, so its card hangs under the turn.
    pub fn begin_resume_dialog(
        &mut self,
        control_id: &str,
        request: &Value,
    ) -> (Pending, Vec<Event>) {
        let (question, input) = resume_dialog(&request["payload"]);
        let mut events = self.close_text_segments();
        let (pending, card) = self.open_card(Card {
            control_id,
            native_id: request["tool_use_id"].as_str().unwrap_or(control_id),
            kind: "user_input",
            feedback: false,
            fields: questions_field(&input),
            input,
            reply: Reply::ResumeDialog(question),
            request,
        });
        events.extend(card);
        (pending, events)
    }

    /// `onElicitation`'s card. `own` is T3's own kept request, which names no app and offers no
    /// answer to remember.
    pub fn begin_elicitation(
        &mut self,
        control_id: &str,
        request: &Value,
        acceptance: Value,
        own: Option<&crate::mcp::client_input::KeptRequest>,
    ) -> (Pending, Vec<Event>) {
        let server = request["mcp_server_name"].as_str().unwrap_or_default();
        let message = request["message"].as_str().unwrap_or_default();
        let mut options = vec![
            json!({"decision": "cancel", "label": "Cancel"}),
            json!({"decision": "decline", "label": "Decline"}),
        ];
        let mut fields = Map::new();
        fields.insert("prompt".into(), json!(message));
        match own {
            None => {
                options.push(
                    json!({"decision": "acceptForSession", "label": "Always allow this session"}),
                );
                let app = request["display_name"]
                    .as_str()
                    .or_else(|| request["title"].as_str())
                    .unwrap_or(server);
                fields.insert("appName".into(), json!(app));
            }
            Some(kept) => {
                if let Some(hooks) = &kept.push_hooks {
                    fields.insert("pushHooks".into(), hooks.clone());
                }
            }
        }
        options.push(json!({"decision": "accept", "label": "Approve"}));
        fields.insert("options".into(), Value::Array(options));
        let mut events = self.close_text_segments();
        let (pending, card) = self.open_card(Card {
            control_id,
            native_id: &format!("mcp-elicitation:{control_id}"),
            kind: "mcp-elicitation",
            feedback: false,
            fields,
            input: Value::Null,
            reply: Reply::Elicitation {
                acceptance,
                grant: own
                    .is_none()
                    .then(|| (server.to_owned(), message.to_owned())),
                message: message.to_owned(),
            },
            request,
        });
        events.extend(card);
        (pending, events)
    }

    /// `buildApprovalRequestArtifacts`: the request, its node and its row.
    fn open_card(&self, card: Card) -> (Pending, Vec<Event>) {
        let now = now_iso();
        let questions = card.fields.contains_key("questions");
        let native = native_ref(card.native_id, "strong");
        let provider_turn_id = self.ctx.provider_turn_id();
        let request_id = ids::runtime_request(DRIVER, &provider_turn_id, card.native_id);
        let node_id = ids::approval_node(&request_id);
        let parent = match card.reply {
            Reply::ResumeDialog(_) => self.ctx.root_node_id.clone(),
            Reply::Tool if !self.tools.contains_key(card.native_id) => {
                self.ctx.root_node_id.clone()
            }
            _ => self::node_id(card.native_id),
        };
        let node = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": parent,
            "rootNodeId": self.ctx.root_node_id,
            "kind": if questions { "user_input_request" } else { "approval_request" },
            "status": "waiting",
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": provider_turn_id,
            "nativeItemRef": native,
            "runtimeRequestId": request_id,
            "checkpointScopeId": null,
            "startedAt": now,
            "completedAt": null,
        });
        let mut runtime_request = json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": provider_turn_id,
            "nativeRequestRef": native,
            "kind": card.kind,
            "status": "pending",
            "responseCapability":
                {"type": "live", "providerSessionId": self.ctx.provider_session_id},
            "createdAt": now,
            "resolvedAt": null,
        });
        if card.feedback {
            runtime_request["responseCapability"]["supportsFeedback"] = json!(true);
        }
        let mut item = json!({
            "id": ids::approval_turn_item(&request_id),
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "nodeId": node_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": provider_turn_id,
            "nativeItemRef": native,
            "parentItemId": null,
            "ordinal": 0,
            "status": "waiting",
            "title": null,
            "startedAt": now,
            "completedAt": null,
            "updatedAt": now,
            "type": if questions { "user_input_request" } else { "approval_request" },
            "requestId": request_id,
        });
        if let Value::Object(object) = &mut item {
            if !questions {
                object.insert("requestKind".into(), json!(card.kind));
            }
            object.extend(card.fields);
        }
        let events = vec![
            self.event("node.updated", Some(&node_id), node.clone()),
            self.event(
                "runtime-request.updated",
                Some(&node_id),
                runtime_request.clone(),
            ),
            self.event("turn-item.updated", Some(&node_id), item.clone()),
        ];
        let pending = Pending {
            control_id: card.control_id.to_owned(),
            tool_use_id: card.native_id.to_owned(),
            input: card.input,
            request: runtime_request,
            node,
            turn_item: item,
            reply: card.reply,
            tool_name: card.request["tool_name"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            suggestions: card.request["permission_suggestions"].clone(),
        };
        (pending, events)
    }

    /// `emitClaudePlanProjection`: a `TodoWrite` list or an `ExitPlanMode` proposal as a plan,
    /// superseding the thread's previous plan of the same kind.
    pub fn plan_projection(
        &mut self,
        native_item_id: &str,
        kind: &str,
        steps: Vec<Value>,
        markdown: &str,
    ) -> Vec<Event> {
        let now = now_iso();
        let projection_id = format!("{kind}:{native_item_id}");
        let plan_id = self
            .plan_ids
            .entry(projection_id.clone())
            .or_insert_with(|| ids::plan(&self.ctx.thread_id, DRIVER, &self.ctx.run_id))
            .clone();
        let node_id = node_id(&projection_id);
        let reference = native_ref(native_item_id, "strong");
        let todo = kind == "todo_list";
        let plan = if todo {
            let status = if steps.iter().all(|step| step["status"] == "completed") {
                "completed"
            } else {
                "active"
            };
            json!({"id": plan_id, "threadId": self.ctx.thread_id, "runId": self.ctx.run_id,
                "nodeId": node_id, "kind": "todo_list", "status": status, "steps": steps})
        } else {
            json!({"id": plan_id, "threadId": self.ctx.thread_id, "runId": self.ctx.run_id,
                "nodeId": node_id, "kind": "proposed_plan", "status": "active",
                "markdown": markdown})
        };
        let node = json!({
            "id": node_id,
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "parentNodeId": self.ctx.root_node_id,
            "rootNodeId": self.ctx.root_node_id,
            "kind": if todo { "todo_list" } else { "plan" },
            "status": "completed",
            "countsForRun": false,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.ctx.provider_turn_id(),
            "nativeItemRef": reference,
            "runtimeRequestId": null,
            "checkpointScopeId": null,
            "startedAt": now,
            "completedAt": now,
        });
        let mut item = json!({
            "id": turn_item_id(&projection_id),
            "threadId": self.ctx.thread_id,
            "runId": self.ctx.run_id,
            "nodeId": node_id,
            "providerThreadId": self.ctx.provider_thread_id,
            "providerTurnId": self.ctx.provider_turn_id(),
            "nativeItemRef": reference,
            "parentItemId": null,
            "ordinal": 0,
            "status": "completed",
            "title": null,
            "startedAt": now,
            "completedAt": now,
            "updatedAt": now,
        });
        let extra = if todo {
            json!({"type": "todo_list", "planId": plan_id, "steps": plan["steps"]})
        } else {
            json!({"type": "proposed_plan", "planId": plan_id, "markdown": markdown,
                "streaming": false})
        };
        if let (Value::Object(item), Value::Object(extra)) = (&mut item, extra) {
            item.extend(extra);
        }
        let key = format!("{}:{kind}", self.ctx.thread_id);
        let mut latest = self
            .ctx
            .latest_plans
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = latest.get(&key).cloned();
        // The ingestor stamps step timing against the stored plan of the same id.
        let same = previous.as_ref().filter(|p| p["id"] == plan["id"]);
        let plan = with_plan_step_durations(&plan, same, &now);
        latest.insert(key, plan.clone());
        drop(latest);
        let mut events = Vec::new();
        if let Some(stored) = previous
            && stored["id"] != plan["id"]
            && (stored["kind"] == "todo_list" || stored["status"] != "completed")
        {
            let mut superseded = stored.clone();
            superseded["status"] = json!("superseded");
            let superseded = with_plan_step_durations(&superseded, Some(&stored), &now);
            let previous_node = superseded["nodeId"].as_str().map(str::to_owned);
            // The replaced list stays with the run that made it.
            let run = superseded["runId"].as_str().map(str::to_owned);
            events.push(
                self.event("plan.updated", previous_node.as_deref(), superseded)
                    .run(run.as_deref()),
            );
        }
        events.push(self.event("node.updated", Some(&node_id), node));
        events.push(self.event("plan.updated", Some(&node_id), plan));
        events.push(self.event("turn-item.updated", Some(&node_id), item));
        events
    }

    pub fn cancel_events(&self, pending: &Pending) -> Vec<Event> {
        let now = now_iso();
        let node_id = pending.node["id"].as_str().map(str::to_owned);
        let mut request = pending.request.clone();
        request["status"] = json!("cancelled");
        request["resolvedAt"] = json!(now);
        let mut node = pending.node.clone();
        node["status"] = json!("cancelled");
        node["completedAt"] = json!(now);
        let mut item = pending.turn_item.clone();
        item["status"] = json!("cancelled");
        item["completedAt"] = json!(now);
        item["updatedAt"] = json!(now);
        vec![
            self.event("runtime-request.updated", node_id.as_deref(), request),
            self.event("node.updated", node_id.as_deref(), node),
            self.event("turn-item.updated", node_id.as_deref(), item),
        ]
    }

    /// The terminal provider turn: open text completes, open tools of a stopped turn show as
    /// interrupted, and the result's usage becomes the turn's usage.
    /// A result that reports a model's context window for the first time republishes the
    /// stream's usage against it.
    pub fn republish_usage(&mut self) -> Vec<Event> {
        let Some(usage) = self
            .stream_usage
            .as_ref()
            .map(|stream| stream.usage.clone())
            .filter(|usage| !usage.is_null())
        else {
            return self
                .outcome
                .compaction_tokens
                .map_or_else(Vec::new, |tokens| self.compacted_usage(tokens));
        };
        self.context_usage(&usage)
    }

    /// A result whose usage joins the steered segments (`absorbHeldResult`).
    pub fn absorb_segment(&mut self, result: &Value, ledger: Option<(i64, i64)>) {
        self.absorb_fallback();
        self.steered_segments.push(result["usage"].clone());
        self.steered_ledger = add_ledger(self.steered_ledger, ledger);
    }

    /// The result of a segment a steer aborted: its streamed reply is cut off.
    pub fn steer_abort(&mut self, result: &Value, ledger: Option<(i64, i64)>) -> Vec<Event> {
        let events = if result["terminal_reason"] == "aborted_streaming" {
            let cutting_off = std::mem::replace(&mut self.cutting_off, true);
            let mut events = self.close_text_segments();
            self.cutting_off = cutting_off;
            events.extend(self.republish_reply(true));
            events
        } else {
            self.last_reply = None;
            Vec::new()
        };
        self.absorb_segment(result, ledger);
        events
    }

    /// A `system_notice` row on the turn.
    pub fn notice(&self, key: &str, text: &str) -> Event {
        let native_id = format!("{key}:{}", self.ctx.provider_turn_id());
        self.notice_item(&native_id, "weak", text, text)
    }

    pub fn finish(
        &mut self,
        status: &str,
        result: Option<&Value>,
        ledger: Option<(i64, i64)>,
    ) -> Vec<Event> {
        self.cutting_off = status != "completed";
        let mut events = self.close_text_segments();
        events.extend(self.end_compaction(status, result));
        if status != "completed" {
            events.extend(self.end_workflows(status));
        }
        // A call with no result by the end of a finished turn never ran.
        let ended = if status == "completed" {
            "failed"
        } else {
            status
        };
        let mut open: Vec<(String, String)> = self
            .tools
            .iter()
            .filter(|(_, tool)| !tool.completed)
            .map(|(id, tool)| (tool.started_at.clone(), id.clone()))
            .collect();
        open.sort();
        for (_, id) in open {
            events.extend(self.tool_events(&id, ended));
        }
        if let Some((id, text)) = self.take_fallback() {
            self.segments.push(Segment {
                key: id.clone(),
                kind: TextKind::Text,
                message_id: id.clone(),
                started_at: self.turn_started_at.clone(),
                text: String::new(),
                dirty: false,
                completed: false,
            });
            self.cutting_off = false;
            events.extend(self.write_segment(&id, true, Some(text)));
        }
        events.extend(self.end_retry(status));
        let completed_at = now_iso();
        let mut turn = self.provider_turn();
        if let Value::Object(turn) = &mut turn {
            turn.remove("tokenUsage");
        }
        turn["status"] = json!(status);
        turn["completedAt"] = json!(completed_at);
        let cursor = self
            .native_message_cursor
            .clone()
            .unwrap_or_else(|| self.ctx.native_turn_id());
        turn["nativeTurnRef"] = native_ref(&cursor, "weak");
        let merged = result.map(|result| with_earlier_segments(result, &self.steered_segments));
        let ledger = if result.is_some() {
            add_ledger(self.steered_ledger, ledger)
        } else {
            ledger
        };
        turn["turnTokenUsage"] = turn_token_usage(
            merged.as_ref(),
            status,
            &self.root_models,
            ledger,
            self.has_subagents(),
        );
        events.push(self.turn_event(turn));
        events
    }
}

/// `textFromClaudeContent`.
/// What a request card shows, and how its answer goes back.
struct Card<'a> {
    control_id: &'a str,
    native_id: &'a str,
    kind: &'a str,
    /// The person can say why they decline.
    feedback: bool,
    fields: Map<String, Value>,
    input: Value,
    reply: Reply,
    request: &'a Value,
}

fn questions_field(input: &Value) -> Map<String, Value> {
    Map::from_iter([("questions".to_owned(), user_input_questions(input))])
}

const COMPACT_ANSWER: &str = "Compact and continue";
const NEVER_ANSWER: &str = "Don't ask again";

/// The resume dialog as a question (`formatClaudeResumeCompactionQuestion`); clients match its
/// words.
fn resume_dialog(payload: &Value) -> (String, Value) {
    let count = |key: &str| {
        payload[key]
            .as_f64()
            .map_or(0, |value| value.max(0.0) as u64)
    };
    let minutes = count("sessionAgeMinutes");
    let age = if minutes >= 60 {
        format!("{}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("{minutes}m")
    };
    let digits = count("estimatedTokens").to_string();
    let mut tokens = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at) % 3 == 0 {
            tokens.push(',');
        }
        tokens.push(digit);
    }
    let question = format!(
        "This session is {age} old and uses {tokens} tokens. Compact it before continuing?"
    );
    let input = json!({"questions": [{
        "header": "Resume session",
        "question": question,
        "options": [
            {"label": COMPACT_ANSWER,
                "description": "Resume with a summary and use fewer tokens."},
            {"label": "Keep full history",
                "description": "Resume without changing the conversation."},
            {"label": NEVER_ANSWER,
                "description": "Keep full history and skip future resume prompts."},
        ],
        "multiSelect": false,
    }]});
    (question, input)
}

pub(crate) fn root_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        content => content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect(),
    }
}

/// `claudeUserInputQuestions`: the questions of an `AskUserQuestion` input.
pub fn user_input_questions(input: &Value) -> Value {
    let questions = input["questions"].as_array().cloned().unwrap_or_default();
    Value::Array(
        questions
            .iter()
            .enumerate()
            .filter_map(|(index, record)| {
                let question = record["question"]
                    .as_str()
                    .map(str::trim)
                    .unwrap_or_default();
                if question.is_empty() || !record.is_object() {
                    return None;
                }
                let header = record["header"]
                    .as_str()
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
                    .map_or_else(|| format!("Question {}", index + 1), str::to_owned);
                let options: Vec<Value> = record["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|option| {
                        let label = option["label"].as_str().map(str::trim).unwrap_or_default();
                        if label.is_empty() {
                            return None;
                        }
                        let description = option["description"]
                            .as_str()
                            .map(str::trim)
                            .filter(|d| !d.is_empty())
                            .unwrap_or(label);
                        let mut out = json!({"label": label, "description": description});
                        if let Some(preview) = option["preview"].as_str() {
                            out["preview"] = json!(preview);
                        }
                        Some(out)
                    })
                    .collect();
                Some(
                    json!({"id": question, "header": header, "question": question,
                    "options": options, "multiSelect": record["multiSelect"] == true}),
                )
            })
            .collect(),
    )
}

/// `claudeTodoSteps`: a `TodoWrite` input's todos as plan steps.
pub fn todo_steps(input: &Value) -> Vec<Value> {
    input["todos"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, todo)| {
            let text = todo["content"].as_str().map(str::trim).unwrap_or_default();
            if text.is_empty() {
                return None;
            }
            let status = match todo["status"].as_str() {
                Some("completed") => "completed",
                Some("in_progress") => "running",
                _ => "pending",
            };
            Some(json!({"id": format!("todo-{index}"), "text": text, "status": status}))
        })
        .collect()
}

/// `claudeProposedPlan`: an `ExitPlanMode` input's plan, trimmed, when it has one.
pub fn proposed_plan(input: &Value) -> Option<String> {
    input["plan"]
        .as_str()
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
        .map(str::to_owned)
}

/// The answer to a pending request: the person's answers or decision, or nothing when it is
/// withdrawn.
pub fn reply(
    pending: &Pending,
    decision: Option<&str>,
    feedback: Option<&str>,
    answers: Option<&Map<String, Value>>,
) -> Value {
    match &pending.reply {
        Reply::Tool => permission_result(pending, decision, feedback),
        Reply::Questions => user_input_result(pending, answers),
        Reply::ResumeDialog(question) => {
            let Some(answers) = answers else {
                return json!({"behavior": "cancelled"});
            };
            let chosen = answers.get(question).map(answer_text);
            let result = match chosen.as_deref() {
                Some(COMPACT_ANSWER) => "compact",
                Some(NEVER_ANSWER) => "never",
                _ => "continue",
            };
            json!({"behavior": "completed", "result": result})
        }
        Reply::Elicitation { acceptance, .. } => match decision {
            Some("accept" | "acceptForSession") => acceptance.clone(),
            Some("cancel") | None => json!({"action": "cancel"}),
            Some(_) => json!({"action": "decline"}),
        },
    }
}

/// `claudeSdkUserInputAnswers` for one answer.
fn answer_text(answer: &Value) -> String {
    match answer {
        Value::Array(values) => values
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The `can_use_tool` answer to an `AskUserQuestion`; no answers means it was withdrawn.
fn user_input_result(pending: &Pending, answers: Option<&Map<String, Value>>) -> Value {
    let Some(answers) = answers else {
        return json!({"behavior": "deny", "message": "User cancelled tool execution.",
            "toolUseID": pending.tool_use_id});
    };
    let answers: Map<String, Value> = answers
        .iter()
        .map(|(question, answer)| (question.clone(), json!(answer_text(answer))))
        .collect();
    json!({"behavior": "allow",
        "updatedInput": {"questions": pending.input["questions"], "answers": answers},
        "toolUseID": pending.tool_use_id})
}

/// The `can_use_tool` answer for the user's decision (`permissionResultFromDecision`).
fn permission_result(pending: &Pending, decision: Option<&str>, feedback: Option<&str>) -> Value {
    match decision {
        Some("accept") => json!({"behavior": "allow", "updatedInput": pending.input,
            "toolUseID": pending.tool_use_id, "decisionClassification": "user_temporary"}),
        Some("acceptForSession") => json!({"behavior": "allow",
            "updatedInput": pending.input, "toolUseID": pending.tool_use_id,
            "decisionClassification": "user_permanent",
            "updatedPermissions": session_permission_updates(pending)}),
        _ => {
            let cancel = decision == Some("cancel");
            let message = match feedback.map(str::trim).filter(|f| !f.is_empty()) {
                Some(feedback) => format!("The user declined this tool call and said:\n{feedback}"),
                None if cancel => "User cancelled tool execution.".to_owned(),
                None => "User declined tool execution.".to_owned(),
            };
            let mut result = json!({"behavior": "deny", "message": message,
                "toolUseID": pending.tool_use_id, "decisionClassification": "user_reject"});
            if cancel {
                result["interrupt"] = json!(true);
            }
            result
        }
    }
}

/// `toSessionPermissionUpdates`. Under an administrator's ceiling, T3 Code's mode is the only
/// one, so Claude's `setMode` suggestions are not granted.
fn session_permission_updates(pending: &Pending) -> Value {
    let managed_ceiling = crate::host::managed_policy::runtime_mode_ceiling().is_some();
    let updates: Vec<Value> = pending
        .suggestions
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|suggestion| !managed_ceiling || suggestion.get("type") != Some(&json!("setMode")))
        .map(|suggestion| {
            let mut update = suggestion.clone();
            update.insert("destination".into(), json!("session"));
            Value::Object(update)
        })
        .collect();
    if updates.is_empty() {
        return json!([{"type": "addRules", "rules": [{"toolName": pending.tool_name}],
            "behavior": "allow", "destination": "session"}]);
    }
    Value::Array(updates)
}

#[cfg(test)]
mod tests {
    /// Node's recorded plain Haiku turn: its result frame and the turnTokenUsage it stored.
    #[test]
    fn turn_usage_matches_the_recorded_node_turn() {
        let result = json!({"subtype": "success", "usage": {"input_tokens": 2,
            "cache_creation_input_tokens": 18087, "cache_read_input_tokens": 22725, "output_tokens": 8,
            "output_tokens_details": {"thinking_tokens": 0}},
            "modelUsage": {"claude-haiku-5-5": {"inputTokens": 2, "outputTokens": 8,
            "cacheReadInputTokens": 22725, "cacheCreationInputTokens": 18087, "contextWindow": 1000000}}});
        let ledger = model_ledger(&result["modelUsage"]);
        let growth = ledger_delta(Some(&Vec::new()), ledger.as_ref());
        let usage = turn_token_usage(
            Some(&result),
            "completed",
            &["claude-haiku-5-5".into()],
            growth,
            false,
        );
        assert_eq!(
            serde_json::to_string(&usage).unwrap(),
            r#"{"usageScope":"main_agent","cachedInputTokens":22725,"cacheCreationTokens":18087,"reasoningTokens":0,"hasSubagents":false,"models":["claude-haiku-5-5"],"otherUsage":{"inputTokens":0,"outputTokens":0},"usageStatus":"complete","inputTokens":40814,"outputTokens":8}"#
        );
        assert_eq!(
            reported_windows(&result["modelUsage"]),
            vec![("claude-haiku-5-5".to_owned(), 1_000_000)]
        );
        // A ledger that went backwards has no growth.
        assert_eq!(
            ledger_delta(
                ledger.as_ref(),
                Some(&vec![("claude-haiku-5-5".into(), (1, 1))])
            ),
            None
        );
    }

    use super::*;

    fn ctx() -> ClaudeContext {
        ClaudeContext {
            thread_id: "t".into(),
            run_id: "run:thread:t:ordinal:1".into(),
            root_node_id: "node:root".into(),
            provider_thread_id: "pt".into(),
            provider_session_id: "ps".into(),
            instance_id: "claudeAgent".into(),
            attempt_id: "run-attempt:run:x:attempt:1".into(),
            provider_turn_ordinal: 1,
            model: "claude-haiku-5-5".into(),
            context_window: super::super::status::claude_context_window(
                "claude-haiku-5-5",
                &Value::Null,
            ),
            latest_plans: LatestPlans::default(),
            tasks: super::super::claude_tasks::Tasks::default(),
            auto_compact_window: None,
        }
    }

    #[test]
    fn streamed_blocks_are_keyed_per_kind() {
        let mut turn = ClaudeTurn::new(ctx());
        let start = |index: i64, kind: &str| {
            json!({"type": "stream_event", "parent_tool_use_id": null, "event": {
                "type": "content_block_start", "index": index, "content_block": {"type": kind}}})
        };
        turn.on_message(&json!({"type": "stream_event", "parent_tool_use_id": null,
            "event": {"type": "message_start", "message": {"id": "msg_1"}}}));
        turn.on_message(&start(0, "thinking"));
        turn.on_message(&start(1, "text"));
        let events = turn.on_message(&json!({"type": "assistant", "parent_tool_use_id": null,
            "message": {"id": "msg_1", "model": "claude-haiku-5-5",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 2, "cache_creation_input_tokens": 10, "output_tokens": 1}}}));
        let item = events
            .iter()
            .find(|e| e.kind == "turn-item.updated")
            .unwrap();
        assert_eq!(
            item.payload["id"],
            "turn-item:provider:claudeAgent:native-item:msg_1%3Atext%3A0"
        );
        let usage = events
            .iter()
            .find(|e| e.kind == "provider-turn.updated")
            .unwrap();
        assert_eq!(usage.payload["tokenUsage"]["inputTokens"], 12);
        assert_eq!(usage.payload["nativeTurnRef"]["strength"], "strong");
    }

    #[test]
    fn bash_approval_has_its_command_and_reason() {
        let mut turn = ClaudeTurn::new(ctx());
        turn.on_message(
            &json!({"type": "assistant", "parent_tool_use_id": null, "message": {
            "id": "msg_2", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash",
                "input": {"command": "printf hi > a"}}]}}),
        );
        let (pending, events) = turn.begin_approval(
            "req-1",
            &json!({"subtype": "can_use_tool", "tool_name": "Bash", "tool_use_id": "toolu_1",
                "input": {"command": "printf hi > a"}, "decision_reason": "writes a file"}),
            false,
        );
        assert_eq!(events[0].payload["parentNodeId"], node_id("toolu_1"));
        assert_eq!(pending.turn_item["prompt"], "printf hi > a");
        assert_eq!(pending.turn_item["reason"], "writes a file");
        assert_eq!(
            permission_result(&pending, Some("accept"), None)["behavior"],
            "allow"
        );
    }
}
