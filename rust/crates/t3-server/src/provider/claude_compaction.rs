//! Claude's side of background compaction (`claudePreparedCompaction.ts`): reads Claude Code's
//! undocumented session transcript. Anything this does not recognize makes the callers give up,
//! so a format change falls back to a blocking /compact instead of losing turns.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use super::background_compaction::{Failure, Prepared, Source, enabled};
use super::claude::ClaudeSession;
use super::stream_json::StreamJsonClient;
use super::{Providers, lock};

/// Written when the fork is made, before an import can claim it.
pub(super) const TITLE: &str = "T3 Code (background compaction)";

/// `CLAUDE_BACKGROUND_COMPACTION_TIMEOUT`.
const COMPACT_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// How the live CLI was opened, for a copy's own process.
pub(super) struct CopyLaunch {
    pub binary: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub initialize: Value,
    pub servers: Option<Value>,
}

fn uuid(entry: &Value) -> Option<&str> {
    entry["uuid"].as_str()
}

fn is_sidechain(entry: &Value) -> bool {
    entry["isSidechain"] == true
}

fn is_chain_entry(entry: &Value) -> bool {
    uuid(entry).is_some()
        && matches!(
            entry["type"].as_str(),
            Some("user" | "assistant" | "attachment" | "system")
        )
        && !is_sidechain(entry)
}

fn is_boundary(entry: &Value) -> bool {
    entry["type"] == "system" && entry["subtype"] == "compact_boundary"
}

fn is_compaction_entry(entry: &Value) -> bool {
    is_boundary(entry) || entry["isCompactSummary"] == true
}

fn is_queued_command(entry: &Value) -> bool {
    entry["attachment"]["type"] == "queued_command"
}

/// A tool result, or an assistant message that ended without calling a tool.
fn is_completed(entry: &Value) -> bool {
    let message = &entry["message"];
    if entry["type"] == "user" {
        return message["content"]
            .as_array()
            .is_some_and(|content| content.iter().any(|block| block["type"] == "tool_result"));
    }
    entry["type"] == "assistant"
        && message["stop_reason"]
            .as_str()
            .is_some_and(|reason| reason != "tool_use")
}

fn block_ids<'a>(entry: &'a Value, kind: &'static str) -> impl Iterator<Item = &'a str> {
    let key = if kind == "tool_use" {
        "id"
    } else {
        "tool_use_id"
    };
    entry["message"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |block| block["type"] == kind)
        .filter_map(move |block| block[key].as_str())
}

fn message_id(entry: &Value) -> Option<&str> {
    (entry["type"] == "assistant")
        .then(|| entry["message"]["id"].as_str())
        .flatten()
}

/// Only a running writer can still complete an unfinished final line.
fn parse(text: &str, live: bool) -> Option<Vec<Value>> {
    let mut entries = Vec::new();
    let mut lines = text.split('\n').peekable();
    while let Some(line) = lines.next() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(entry) if entry.is_object() => entries.push(entry),
            Err(_) if live && lines.peek().is_none() => break,
            _ => return None,
        }
    }
    Some(entries)
}

/// `isUnusedClaudeCompaction`: a fork can also be opened from Claude itself. Never append to or
/// delete someone else's work.
pub(super) fn is_unused(text: &str) -> bool {
    let Some(entries) = parse(text, false) else {
        return false;
    };
    let title = entries
        .iter()
        .rfind(|entry| entry["type"] == "custom-title")
        .and_then(|entry| entry["customTitle"].as_str());
    title == Some(TITLE)
        && entries.iter().all(|entry| {
            if !entry["forkedFrom"].is_null() || is_sidechain(entry) {
                return true;
            }
            if is_queued_command(entry) || entry["type"] == "assistant" {
                return false;
            }
            if entry["type"] == "queue-operation" && entry["operation"] == "enqueue" {
                return entry["content"] == "/compact";
            }
            if entry["type"] != "user" || entry["isCompactSummary"] == true {
                return true;
            }
            entry["message"]["content"].as_str().is_some_and(|content| {
                [
                    "<local-command-caveat>",
                    "<local-command-stdout>",
                    "<command-name>/compact</command-name>",
                ]
                .iter()
                .any(|own| content.starts_with(own))
            })
        })
}

/// The active branch from its first entry to the newest one, following `parentUuid`, as indices.
/// Other entries with an id, such as progress, can sit between two chain entries.
fn active_chain(entries: &[Value]) -> Option<Vec<usize>> {
    let mut by_uuid: HashMap<&str, usize> = HashMap::new();
    let mut head = None;
    for (index, entry) in entries.iter().enumerate() {
        let Some(id) = uuid(entry).filter(|_| !is_sidechain(entry)) else {
            continue;
        };
        by_uuid.insert(id, index);
        if is_chain_entry(entry) {
            head = Some(index);
        }
    }
    let mut chain = Vec::new();
    let mut steps = 0;
    let mut next = head;
    while let Some(index) = next {
        let entry = &entries[index];
        if is_chain_entry(entry) {
            chain.push(index);
        }
        steps += 1;
        if steps > by_uuid.len() {
            return None;
        }
        match entry.get("parentUuid") {
            Some(Value::Null) => break,
            Some(Value::String(parent)) => next = Some(*by_uuid.get(parent.as_str())?),
            _ => return None,
        }
    }
    chain.reverse();
    Some(chain)
}

fn compacted_after(entries: &[Value], id: &str) -> bool {
    entries
        .iter()
        .position(|entry| uuid(entry) == Some(id))
        .is_none_or(|index| entries[index + 1..].iter().any(is_compaction_entry))
}

/// Entries placed after one of the tail's messages: parallel calls, then their results.
#[derive(Default)]
struct Group {
    calls: Vec<usize>,
    direct: Vec<usize>,
    linked: Vec<usize>,
}

/// `tailWithParallelCalls`: the chain after the cut plus parallel calls on sibling branches,
/// placed as the SDK loader does: after the message's last chain entry, calls then results by
/// timestamp; a result linked only by tool id joins only while its call is unanswered. `None` for
/// an unplaceable branch (rewind).
fn tail_with_parallel_calls(
    entries: &[Value],
    chain: &[usize],
    cut_index: usize,
    cut: &str,
) -> Option<Vec<usize>> {
    let tail = &chain[cut_index + 1..];
    let on_chain: HashSet<&str> = chain.iter().filter_map(|at| uuid(&entries[*at])).collect();
    let after_cut = entries.iter().position(|entry| uuid(entry) == Some(cut))? + 1;
    let mut seen: HashSet<&str> = HashSet::new();
    let off_chain: Vec<usize> = (after_cut..entries.len())
        .filter(|at| {
            let entry = &entries[*at];
            is_chain_entry(entry)
                && uuid(entry).is_some_and(|id| !on_chain.contains(id) && seen.insert(id))
        })
        .collect();
    if off_chain.is_empty() {
        return Some(tail.to_vec());
    }
    let anchors: HashMap<&str, usize> = tail
        .iter()
        .filter_map(|at| Some((message_id(&entries[*at])?, *at)))
        .collect();
    let mut group_of: HashMap<&str, &str> = HashMap::new();
    let mut call_owners: HashMap<&str, &str> = HashMap::new();
    for at in tail.iter().chain(&off_chain) {
        let entry = &entries[*at];
        let (Some(message), Some(id)) = (message_id(entry), uuid(entry)) else {
            continue;
        };
        group_of.insert(id, message);
        call_owners.extend(block_ids(entry, "tool_use").map(|call| (call, message)));
    }
    let mut answered: HashSet<&str> = chain
        .iter()
        .flat_map(|at| block_ids(&entries[*at], "tool_result"))
        .collect();
    let mut placed: HashMap<usize, Group> = HashMap::new();
    for at in off_chain {
        let entry = &entries[at];
        if is_queued_command(entry) {
            return None;
        }
        if entry["type"] == "assistant" {
            let anchor = *anchors.get(message_id(entry)?)?;
            placed.entry(anchor).or_default().calls.push(at);
            continue;
        }
        let results: Vec<&str> = block_ids(entry, "tool_result").collect();
        let Some(first) = results.first() else {
            continue;
        };
        let parent = entry["parentUuid"]
            .as_str()
            .and_then(|parent| group_of.get(parent).copied());
        let owner = call_owners.get(first).copied().filter(|owner| {
            results
                .iter()
                .all(|id| call_owners.get(id).copied() == Some(*owner))
        });
        let anchor = *anchors.get(parent.or(owner)?)?;
        let group = placed.entry(anchor).or_default();
        if parent.is_some() {
            group.direct.push(at);
        } else {
            group.linked.push(at);
        }
    }
    let time = |at: usize| entries[at]["timestamp"].as_str().unwrap_or_default();
    // Results at one timestamp keep the order of their calls, as the loader collects them.
    let mut first_at: HashMap<&str, usize> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(id) = uuid(entry) {
            first_at.entry(id).or_insert(index);
        }
    }
    let call_position = |at: &usize| {
        entries[*at]["parentUuid"]
            .as_str()
            .and_then(|parent| first_at.get(parent).copied())
            .unwrap_or(0)
    };
    let mut out = Vec::new();
    for at in tail {
        out.push(*at);
        let Some(mut group) = placed.remove(at) else {
            continue;
        };
        answered.extend(
            group
                .direct
                .iter()
                .flat_map(|result| block_ids(&entries[*result], "tool_result")),
        );
        group.linked.retain(|result| {
            let ids: Vec<&str> = block_ids(&entries[*result], "tool_result").collect();
            let unanswered = ids.iter().any(|id| !answered.contains(id));
            if unanswered {
                answered.extend(ids);
            }
            unanswered
        });
        group.calls.sort_by_key(|at| time(*at));
        group.direct.sort_by_key(call_position);
        let mut results = group.direct;
        results.extend(group.linked);
        results.sort_by_key(|at| time(*at));
        out.extend(group.calls);
        out.extend(results);
    }
    Some(out)
}

/// `claudeCompactionCutPoint`: the newest completed entry on the session's active branch, the
/// point to copy it at.
pub(super) fn cut_point(transcript: &str) -> Option<String> {
    let entries = parse(transcript, true)?;
    let chain = active_chain(&entries)?;
    // Every tool call up to the cut must have its result by then, or the tail would carry a
    // result whose call the summary replaced. A result on a sibling branch counts: the fork keeps
    // it. A chain message's parallel calls sit on sibling entries; a rewound branch's do not count.
    let chain_messages: HashSet<&str> = chain
        .iter()
        .filter_map(|at| message_id(&entries[*at]))
        .collect();
    let mut calls_of: HashMap<&str, HashSet<&str>> = HashMap::new();
    for entry in entries.iter().filter(|entry| !is_sidechain(entry)) {
        if let Some(id) = message_id(entry) {
            calls_of
                .entry(id)
                .or_default()
                .extend(block_ids(entry, "tool_use"));
        }
    }
    let parallel: HashSet<&str> = calls_of
        .into_values()
        .filter(|calls| calls.len() > 1)
        .flatten()
        .collect();
    let mut answered: HashSet<&str> = HashSet::new();
    let mut open: HashSet<&str> = HashSet::new();
    let mut read = 0;
    let mut cut = None;
    for at in &chain {
        while read <= *at {
            let seen = &entries[read];
            read += 1;
            if is_sidechain(seen) {
                continue;
            }
            answered.extend(block_ids(seen, "tool_result"));
            if message_id(seen).is_some_and(|id| chain_messages.contains(id)) {
                open.extend(block_ids(seen, "tool_use"));
            }
        }
        let entry = &entries[*at];
        open.extend(block_ids(entry, "tool_use"));
        open.retain(|id| !answered.contains(id));
        // Only the first parallel call's result continues the chain, so a result of a parallel
        // call can be left behind by the next entry; the next assistant entry is the cut instead.
        if open.is_empty()
            && is_completed(entry)
            && !block_ids(entry, "tool_result").any(|id| parallel.contains(id))
        {
            cut = uuid(entry);
        }
    }
    cut.filter(|cut| !compacted_after(&entries, cut))
        .map(str::to_owned)
}

pub(super) struct TailInput<'a> {
    pub source: &'a str,
    pub source_live: bool,
    /// The last finished turn's message, which must be on the branch that is carried over.
    pub settled_cursor: Option<&'a str>,
    pub copy: &'a str,
    pub source_id: &'a str,
    pub copy_id: &'a str,
    pub cut_point: &'a str,
}

pub(super) struct Tail {
    pub lines: Vec<String>,
    /// The attachment budget of what the copy retained, when that can be told.
    pub budget: Option<Value>,
}

/// `claudePreparedCompactionTail`: the lines that append the source's work after the cut to the
/// compacted copy, or `None` when the source no longer continues from the cut (compacted, rewound)
/// or an entry is not one this understands. Each appended entry is re-chained after the copy's
/// newest entry and records the source entry it came from, as Claude's own fork does.
pub(super) fn tail(input: &TailInput) -> Option<Tail> {
    let source = parse(input.source, input.source_live)?;
    let copy = parse(input.copy, false)?;
    let chain = active_chain(&source)?;
    let cut_index = chain
        .iter()
        .position(|at| uuid(&source[*at]) == Some(input.cut_point))?;
    if compacted_after(&source, input.cut_point) {
        return None;
    }
    let copied_cut = copy
        .iter()
        .rposition(|entry| entry["forkedFrom"]["messageUuid"] == input.cut_point)?;
    let boundary = copy
        .iter()
        .rposition(is_boundary)
        .filter(|boundary| *boundary > copied_cut)?;
    if !copy[boundary + 1..]
        .iter()
        .any(|entry| is_chain_entry(entry) && entry["isCompactSummary"] == true)
    {
        return None;
    }
    let mut parent = uuid(copy.iter().rfind(|entry| is_chain_entry(entry))?)?.to_owned();
    let tail = tail_with_parallel_calls(&source, &chain, cut_index, input.cut_point)?;
    if let Some(cursor) = input.settled_cursor
        && !chain
            .iter()
            .chain(&tail)
            .any(|at| uuid(&source[*at]) == Some(cursor))
    {
        return None;
    }
    // Every call in the tail gets exactly one result after it and no entry repeats, or the copy
    // would not match what Claude loads. A call a Stop cut off falls back too.
    let mut calls: HashSet<&str> = HashSet::new();
    let mut results: HashSet<&str> = HashSet::new();
    let mut ids: HashSet<&str> = HashSet::new();
    for at in &tail {
        let entry = &source[*at];
        if !ids.insert(uuid(entry)?)
            || !block_ids(entry, "tool_use").all(|id| calls.insert(id))
            || !block_ids(entry, "tool_result").all(|id| calls.contains(id) && results.insert(id))
        {
            return None;
        }
    }
    if results.len() != calls.len() {
        return None;
    }
    let mut copied: HashMap<&str, String> = HashMap::new();
    let mut lines = Vec::new();
    for at in &tail {
        let entry = &source[*at];
        if entry["sessionId"] != input.source_id {
            return None;
        }
        let source_uuid = uuid(entry)?;
        let id = crate::orchestration::ids::uuid();
        copied.insert(source_uuid, id.clone());
        let mut fields: Map<String, Value> = entry.as_object()?.clone();
        fields.shift_remove("logicalParentUuid");
        let assistant = fields
            .shift_remove("sourceToolAssistantUUID")
            .and_then(|id| copied.get(id.as_str()?).cloned());
        fields.insert("uuid".into(), json!(id));
        fields.insert("parentUuid".into(), json!(parent));
        fields.insert("sessionId".into(), json!(input.copy_id));
        fields.insert(
            "forkedFrom".into(),
            json!({"sessionId": input.source_id, "messageUuid": source_uuid}),
        );
        if let Some(assistant) = assistant {
            fields.insert("sourceToolAssistantUUID".into(), json!(assistant));
        }
        lines.push(Value::Object(fields).to_string());
        parent = id;
    }
    // Claude resumes at the newest last-prompt's leaf when the copy has one.
    if !tail.is_empty() && copy.iter().any(|entry| entry["type"] == "last-prompt") {
        lines.push(
            json!({"type": "last-prompt", "leafUuid": parent, "sessionId": input.copy_id})
                .to_string(),
        );
    }
    // Claude relinks preserved messages from before the boundary when it resumes the copy.
    // Older versions only identify a segment, so the source's conservative budget stays there.
    let metadata = &copy[boundary]["compactMetadata"];
    let preserved = &metadata["preservedMessages"];
    let kept = preserved["allUuids"]
        .as_array()
        .or_else(|| preserved["uuids"].as_array());
    let carried = tail.iter().map(|at| &source[*at]);
    let retained: Option<Vec<&Value>> = match kept {
        Some(kept) => {
            let keep: HashSet<&str> = kept.iter().filter_map(Value::as_str).collect();
            let retained: Vec<&Value> = copy
                .iter()
                .filter(|entry| uuid(entry).is_some_and(|id| keep.contains(id)))
                .collect();
            (retained.len() == keep.len()).then(|| retained.into_iter().chain(carried).collect())
        }
        None => (preserved.is_null() && metadata["preservedSegment"].is_null())
            .then(|| carried.collect()),
    };
    Some(Tail {
        lines,
        budget: retained.map(|entries| super::claude_attachments::retained_budget(&entries)),
    })
}

/// The argv of a copy's CLI: the live one's, resuming the copy with the live selection and no way
/// to ask the user anything.
pub(super) fn copy_args(
    live: &[String],
    model: &str,
    effort: Option<&str>,
    copy_id: &str,
) -> Vec<String> {
    let mut args = Vec::with_capacity(live.len() + 1);
    for arg in live {
        if arg.starts_with("--model=") {
            args.extend(effort.map(|effort| format!("--effort={effort}")));
            args.push(format!("--model={model}"));
            args.push(format!("--resume={copy_id}"));
        } else if ![
            "--effort=",
            "--resume=",
            "--resume-session-at=",
            "--session-id=",
            "--permission-prompt-tool=",
        ]
        .iter()
        .any(|dropped| arg.starts_with(dropped))
        {
            args.push(arg.clone());
        }
    }
    args
}

/// The session's transcript; reading and parsing it can take a while.
async fn read(config_dir: &Path, session_id: &str) -> Option<(PathBuf, String)> {
    let (config_dir, session_id) = (config_dir.to_owned(), session_id.to_owned());
    tokio::task::spawn_blocking(move || {
        let path = super::claude_fork::locate(&config_dir, &session_id)?;
        let text = std::fs::read_to_string(&path).ok()?;
        Some((path, text))
    })
    .await
    .ok()?
}

async fn config_dir(providers: &Providers, instance_id: &str) -> Option<PathBuf> {
    let config = &providers.engine().config;
    let launch = super::claude::launch_base(&super::instance_entry(config, instance_id));
    super::claude_fork::config_dir(&launch.env)
}

/// `prepareCompaction`: runs /compact on a fork of the session in its own process, opened like
/// the live one. Ends early when `dropped` resolves.
pub(super) async fn prepare(
    providers: &Arc<Providers>,
    provider_session_id: &str,
    source: &Source,
    dropped: oneshot::Receiver<()>,
) -> Result<Prepared, Failure> {
    let made = Mutex::new(None);
    let result = tokio::select! {
        result = compact_copy(providers, provider_session_id, source, &made) => {
            result.map_err(Failure::Failed)
        }
        _ = dropped => Err(Failure::Dropped),
    };
    let left = lock(&made).take();
    if result.is_err()
        && let Some(native_id) = left
    {
        let copy = Prepared {
            native_id,
            source_native_id: source.native_id.clone(),
            ..Prepared::default()
        };
        remove_unused(&copy, config_dir(providers, &source.instance_id).await).await;
    }
    result
}

async fn compact_copy(
    providers: &Arc<Providers>,
    provider_session_id: &str,
    source: &Source,
    made: &Mutex<Option<String>>,
) -> Result<Prepared, String> {
    let native_id = &source.native_id;
    let session = providers
        .claude
        .live(provider_session_id, native_id)
        .await
        .ok_or("Claude is not running this session, so it cannot compact a copy of it")?;
    if !session.runs_selection(&source.selection).await {
        return Err(
            "Claude runs this session with another model selection than the thread's".into(),
        );
    }
    let config_dir = config_dir(providers, &source.instance_id)
        .await
        .ok_or("Claude has no config directory.")?;
    let no_step = "Claude's transcript has no completed step to compact up to";
    let (_, text) = read(&config_dir, native_id).await.ok_or(no_step)?;
    let cut = tokio::task::spawn_blocking(move || cut_point(&text))
        .await
        .ok()
        .flatten()
        .ok_or(no_step)?;
    let unable = |error: String| format!("Claude could not compact a copy of the session: {error}");
    let (from, up_to) = (native_id.clone(), cut.clone());
    let forked = tokio::task::spawn_blocking(move || {
        super::claude_fork::fork_session(&config_dir, &from, Some(&up_to), Some(TITLE))
    })
    .await
    .map_err(|error| unable(error.to_string()))?
    .map_err(unable)?;
    let copy_id = forked.session_id;
    *lock(made) = Some(copy_id.clone());
    let launch = &session.copy;
    let scope = session.scope();
    let (model, options) = (
        source.selection["model"].as_str().unwrap_or_default(),
        &source.selection["options"],
    );
    let args = copy_args(
        &launch.args,
        &scope.api_model(model, options),
        scope.effort(model, options).as_deref(),
        &copy_id,
    );
    let _installed = providers.installations.hold(&source.instance_id).await;
    let (client, inbound) = StreamJsonClient::open(
        &launch.binary,
        &args,
        Path::new(&session.cwd),
        &launch.env,
        None,
    )
    .await
    .map_err(|error| unable(error.to_string()))?;
    let (after, at_cut) =
        tokio::time::timeout(COMPACT_TIMEOUT, run_compact(&client, inbound, launch))
            .await
            .map_err(|_| unable("it took too long".into()))?
            .map_err(unable)?
            .ok_or("Claude did not compact the copy")?;
    // Its last lines are written once the process is gone.
    client.close().await;
    // Without its size the copy cannot be shown to fit once the tail is added.
    let (Some(after), Some(at_cut)) = (after, at_cut) else {
        return Err("Claude did not report the copy's size".into());
    };
    lock(made).take();
    Ok(Prepared {
        native_id: copy_id,
        source_native_id: native_id.clone(),
        cut_point: cut,
        after_tokens: Some(after),
        tokens_at_cut: Some(at_cut),
        ..Prepared::default()
    })
}

type Sizes = (Option<f64>, Option<f64>);

/// The copy's size after /compact and before it; `None` when Claude did not compact.
async fn run_compact(
    client: &StreamJsonClient,
    mut inbound: super::stream_json::Inbound,
    launch: &CopyLaunch,
) -> Result<Option<Sizes>, String> {
    let ask = async |request: Value| {
        let answer = client.control(request).await;
        answer.map_err(|error| error.to_string())
    };
    ask(launch.initialize.clone()).await?;
    if let Some(servers) = &launch.servers {
        // A server that does not connect leaves a summary to make all the same.
        let _ = ask(json!({"subtype": "mcp_set_servers", "servers": servers})).await;
    }
    client
        .send(
            &json!({"type": "user", "message": {"role": "user", "content": "/compact"},
            "parent_tool_use_id": null}),
        )
        .await
        .map_err(|error| error.to_string())?;
    let mut sizes = (None, None);
    while let Some(message) = inbound.recv().await {
        if message["type"] == "result" {
            let done = message["subtype"] == "success" && message["is_error"] != true;
            return Ok(done.then_some(sizes));
        }
        if message["type"] == "system" && message["subtype"] == "compact_boundary" {
            let metadata = &message["compact_metadata"];
            let count = |key: &str| {
                let tokens = metadata[key].as_f64().filter(|tokens| *tokens > 0.0);
                tokens.map(f64::round)
            };
            sizes = (count("post_tokens"), count("pre_tokens"));
        }
    }
    Ok(None)
}

/// `discardPreparedCompaction`.
pub(super) async fn discard(providers: &Providers, instance_id: &str, prepared: &Prepared) {
    remove_unused(prepared, config_dir(providers, instance_id).await).await;
}

async fn remove_unused(prepared: &Prepared, config_dir: Option<PathBuf>) {
    let Some(config_dir) = config_dir.filter(|_| prepared.native_id != prepared.source_native_id)
    else {
        return;
    };
    let native_id = prepared.native_id.clone();
    let removed = tokio::task::spawn_blocking(move || {
        let Some(path) = super::claude_fork::locate(&config_dir, &native_id) else {
            return Ok(());
        };
        if !is_unused(&std::fs::read_to_string(&path)?) {
            return Ok(());
        }
        std::fs::remove_file(&path)?;
        match std::fs::remove_dir_all(path.with_extension("")) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    })
    .await;
    if let Ok(Err(error)) = removed {
        eprintln!("claude: could not discard a prepared compaction: {error}");
    }
}

/// `applyPreparedCompaction`: appends what the session did since the cut to the copy and moves
/// the provider thread there. `None` when the session has work left or moved past the copy.
pub(super) async fn apply(
    providers: &Arc<Providers>,
    provider_session_id: &str,
    instance_id: &str,
    thread: &Value,
    prepared: &Prepared,
) -> Result<Option<Value>, String> {
    let source_id = &prepared.source_native_id;
    if thread["nativeThreadRef"]["nativeId"] != source_id.as_str()
        || !thread["nativeConversationHeadRef"].is_null()
    {
        return Ok(None);
    }
    let session = providers.claude.live(provider_session_id, source_id).await;
    let busy = || session.as_ref().is_some_and(|session| session.owes_work());
    let Some(config_dir) = config_dir(providers, instance_id).await else {
        return Ok(None);
    };
    if busy() {
        return Ok(None);
    }
    let Some((copy_path, copy)) = read(&config_dir, &prepared.native_id).await else {
        return Ok(None);
    };
    let copy: Arc<str> = copy.into();
    let cursor = session
        .as_ref()
        .and_then(|session| lock(&session.settled_cursor).clone());
    let plan = async |source: String, live: bool| {
        let (copy, cursor) = (copy.clone(), cursor.clone().filter(|_| !live));
        let (source_id, copy_id, cut) = (
            source_id.clone(),
            prepared.native_id.clone(),
            prepared.cut_point.clone(),
        );
        tokio::task::spawn_blocking(move || {
            tail(&TailInput {
                source: &source,
                source_live: live,
                settled_cursor: cursor.as_deref(),
                copy: &copy,
                source_id: &source_id,
                copy_id: &copy_id,
                cut_point: &cut,
            })
        })
        .await
        .ok()
        .flatten()
    };
    if !is_unused(&copy) {
        return Ok(None);
    }
    let Some((_, open)) = read(&config_dir, source_id).await else {
        return Ok(None);
    };
    if plan(open, true).await.is_none() || busy() {
        return Ok(None);
    }
    // Claude can still be writing the turn's last entries; only an exited process is done.
    if let Some(session) = &session
        && let Some(launching) = session.close_process().await
    {
        let written = providers.engine().write(vec![launching], Vec::new()).await;
        written.map_err(|error| error.to_string())?;
    }
    let Some((_, settled)) = read(&config_dir, source_id).await else {
        return Ok(None);
    };
    let Some(planned) = plan(settled, false).await else {
        return Ok(None);
    };
    let changed = |error: std::io::Error| error.to_string();
    if tokio::fs::read(&copy_path).await.map_err(changed)? != copy.as_bytes() {
        return Ok(None);
    }
    if !planned.lines.is_empty() {
        use tokio::io::AsyncWriteExt as _;
        let mut added = String::new();
        if !copy.ends_with('\n') {
            added.push('\n');
        }
        for line in &planned.lines {
            added.push_str(line);
            added.push('\n');
        }
        let mut file = tokio::fs::OpenOptions::new()
            .append(true)
            .open(&copy_path)
            .await
            .map_err(changed)?;
        file.write_all(added.as_bytes()).await.map_err(changed)?;
        file.flush().await.map_err(changed)?;
    }
    let mut moved = thread.clone();
    moved["nativeThreadRef"]["nativeId"] = json!(prepared.native_id);
    let known = moved["nativeMetadata"].is_object();
    if known || planned.budget.is_some() {
        let mut metadata = match moved["nativeMetadata"].take() {
            Value::Object(metadata) => metadata,
            _ => Map::new(),
        };
        // The next turn renames the fork to the thread's title and sends the app notes again.
        metadata.shift_remove("claudeDeliveredAppContext");
        metadata.shift_remove("title");
        if let Some(budget) = planned.budget {
            metadata.insert("claudeAttachmentBudget".into(), budget);
        }
        moved["nativeMetadata"] = Value::Object(metadata);
    }
    Ok(Some(moved))
}

impl ClaudeSession {
    /// Reads the point Claude compacts at once a turn reported usage without it
    /// (`autoCompactThresholdReads`). A failed read is tried again on the turn's next usage.
    pub(super) fn read_compaction_point(
        self: &Arc<Self>,
        providers: &Arc<Providers>,
        usage: &Value,
    ) {
        let point = &self.compaction_point;
        if !usage["autoCompactThreshold"].is_null()
            || !point.stale.load(Ordering::SeqCst)
            || !enabled(providers)
            || !point.stale.swap(false, Ordering::SeqCst)
        {
            return;
        }
        let session = self.clone();
        tokio::spawn(async move {
            let selection = session.selection.lock().await.clone();
            let answer = tokio::time::timeout(
                Duration::from_secs(15),
                session
                    .client
                    .control(json!({"subtype": "get_context_usage", "detail": "summary"})),
            )
            .await;
            let point = &session.compaction_point;
            // Another process or a selection applied meanwhile makes the answer stale.
            if let Ok(Ok(usage)) = answer
                && !session.process_gone.load(Ordering::Relaxed)
                && *session.selection.lock().await == selection
            {
                *lock(&point.tokens) = usage["autoCompactThreshold"]
                    .as_i64()
                    .filter(|_| usage["isAutoCompactEnabled"] == true);
            } else {
                point.stale.store(true, Ordering::SeqCst);
            }
        });
    }
}

/// `autoCompactThresholds`: the context size at which this process compacts on its own.
pub(super) struct Point {
    pub tokens: Mutex<Option<i64>>,
    /// Nothing asked for it since the turn started or the selection changed.
    pub stale: std::sync::atomic::AtomicBool,
}

impl Default for Point {
    fn default() -> Self {
        Self {
            tokens: Mutex::default(),
            stale: std::sync::atomic::AtomicBool::new(true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: &str, parent: Option<&str>, content: Value) -> Value {
        json!({"type": "user", "uuid": id, "parentUuid": parent, "sessionId": "s",
            "timestamp": id, "message": {"role": "user", "content": content}})
    }

    fn assistant(id: &str, parent: &str, message: &str, stop: &str, content: Value) -> Value {
        json!({"type": "assistant", "uuid": id, "parentUuid": parent, "sessionId": "s",
            "timestamp": id,
            "message": {"id": message, "stop_reason": stop, "content": content}})
    }

    fn text(entries: &[Value]) -> String {
        entries.iter().map(|entry| format!("{entry}\n")).collect()
    }

    fn call(id: &str) -> Value {
        json!([{"type": "tool_use", "id": id, "name": "Bash", "input": {}}])
    }

    fn result(id: &str) -> Value {
        json!([{"type": "tool_result", "tool_use_id": id, "content": "ok"}])
    }

    #[test]
    fn a_copy_is_cut_after_the_last_answered_call_and_takes_the_rest_along() {
        let source = vec![
            user("01", None, json!("Go")),
            assistant("02", "01", "m1", "tool_use", call("t1")),
            user("03", Some("02"), result("t1")),
            // Two parallel calls: the second call and its result sit on a sibling branch.
            assistant("04", "03", "m2", "tool_use", call("t2")),
            assistant("05", "04", "m2", "tool_use", call("t3")),
            user("06", Some("04"), result("t2")),
            user("07", Some("05"), result("t3")),
            assistant(
                "08",
                "07",
                "m3",
                "end_turn",
                json!([{"type": "text", "text": "Done"}]),
            ),
        ];
        assert_eq!(cut_point(&text(&source[..5])).as_deref(), Some("03"));
        assert_eq!(cut_point(&text(&source)).as_deref(), Some("08"));

        let mut copied = source[2].clone();
        copied["uuid"] = json!("c3");
        copied["forkedFrom"] = json!({"sessionId": "s", "messageUuid": "03"});
        let copy = vec![
            copied,
            json!({"type": "custom-title", "customTitle": TITLE}),
            json!({"type": "system", "subtype": "compact_boundary", "uuid": "c4",
                "parentUuid": null, "compactMetadata": {}}),
            json!({"type": "user", "uuid": "c5", "parentUuid": "c4", "isCompactSummary": true,
                "message": {"content": "Summary"}}),
        ];
        let (source, copy) = (text(&source), text(&copy));
        assert!(is_unused(&copy));
        let input = TailInput {
            source: &source,
            source_live: false,
            settled_cursor: Some("08"),
            copy: &copy,
            source_id: "s",
            copy_id: "copy",
            cut_point: "03",
        };
        let planned = tail(&input).expect("the tail fits the copy");
        let lines: Vec<Value> = planned
            .lines
            .iter()
            .map(|line| serde_json::from_str(line).expect("a transcript line"))
            .collect();
        let origins: Vec<&str> = lines
            .iter()
            .filter_map(|line| line["forkedFrom"]["messageUuid"].as_str())
            .collect();
        assert_eq!(origins, ["04", "05", "06", "07", "08"]);
        assert_eq!(lines[0]["parentUuid"], "c5");
        assert_eq!(lines[4]["parentUuid"], lines[3]["uuid"]);
        // A turn that ended on another branch was rewound.
        assert!(
            tail(&TailInput {
                settled_cursor: Some("99"),
                ..input
            })
            .is_none()
        );
    }

    #[test]
    fn a_copy_someone_else_used_is_left_alone() {
        let title = json!({"type": "custom-title", "customTitle": TITLE});
        let prompt = user("01", None, json!("Hello from another client"));
        assert!(is_unused(&text(std::slice::from_ref(&title))));
        assert!(!is_unused(&text(&[title, prompt])));
    }
}
