//! Find in one thread: `orchestration.searchThread` and `searchThreadStream`
//! (`apps/server/src/orchestration-v2/ThreadFind.ts`). Matches are counted in the text the chat
//! renders, so clients can highlight by occurrence.

mod blocks;
mod codex;
mod html;
mod insights;
mod legacy;
mod links;
mod matches;
mod plan;
mod text;
mod tree;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::thread::{ThreadReadError, read_thread_projection};
use super::wire::compact_dynamic_tool_output;
use crate::SharedState;
use t3_protocol::rpc::{CauseReason, Exit};

use crate::rpc::Reply;
use crate::schema::{Decoded, array, integer, literal, object, text as string, trimmed};
use matches::Query;
use text::{Context, Skill};

const IDLE: Duration = Duration::from_secs(60);
/// The most text one thread may keep rendered between searches.
const KEPT_BYTES: usize = 2 * 1024 * 1024;
const KEPT_DOCUMENTS: usize = 8_192;
const KEPT_SCANS: usize = 8;
const NAVIGATION: usize = 17;

/// A message or plan as rendered.
struct Document {
    entry_id: String,
    run_id: Value,
    segments: Vec<String>,
}

struct Rendered {
    key: String,
    sequence: i64,
    sources: Vec<String>,
    documents: Vec<Document>,
}

#[derive(Default)]
struct Kept {
    rendered: Option<Arc<Rendered>>,
    /// Searches whose counts are known, so their answer comes in one frame.
    scans: VecDeque<(String, i64)>,
    searches: u64,
}

#[derive(Clone, Default)]
pub struct Finder(Arc<Mutex<Kept>>);

struct Start {
    entry_id: String,
    occurrence: usize,
    near: Option<(String, String)>,
}

struct Input {
    thread_id: String,
    is_dark: Option<bool>,
    provider: Option<String>,
    skills: Option<Vec<Skill>>,
    query: String,
    index: Option<usize>,
    offset: i64,
    start: Option<Start>,
}

fn natural(value: &Value) -> Decoded {
    let number = integer(value)?;
    if number.as_f64().is_some_and(|number| number < 0.0) {
        return Err("Expected a value greater than or equal to 0".into());
    }
    Ok(number)
}

fn decode(payload: &Value) -> Result<Input, String> {
    let id = trimmed(usize::MAX);
    let skill = |value: &Value| {
        object(
            value,
            "object",
            &[
                ("name", true, &string(200)),
                ("displayName", false, &string(200)),
            ],
        )
    };
    let near = |value: &Value| {
        object(
            value,
            "object",
            &[
                ("before", true, &string(256)),
                ("after", true, &string(256)),
            ],
        )
    };
    let start = |value: &Value| {
        object(
            value,
            "object",
            &[
                ("entryId", true, &id),
                ("occurrence", true, &natural),
                ("near", false, &near),
            ],
        )
    };
    let input = object(
        payload,
        "object",
        &[
            ("threadId", true, &id),
            ("theme", false, &literal(&["dark", "light"])),
            ("providerInstanceId", false, &id),
            ("skills", false, &|value: &Value| {
                array(value, 1_000, &skill)
            }),
            ("query", true, &trimmed(200)),
            ("index", false, &natural),
            ("offset", false, &integer),
            ("start", false, &start),
        ],
    )?;
    let owned = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let count = |value: &Value| usize::try_from(value.as_f64().unwrap_or_default() as u64).ok();
    Ok(Input {
        thread_id: owned(&input["threadId"]),
        is_dark: input["theme"].as_str().map(|theme| theme == "dark"),
        provider: input["providerInstanceId"].as_str().map(str::to_owned),
        skills: input["skills"].as_array().map(|skills| labelled(skills)),
        query: owned(&input["query"]),
        index: input.get("index").and_then(count),
        offset: input["offset"].as_f64().unwrap_or_default() as i64,
        start: input.get("start").map(|start| Start {
            entry_id: owned(&start["entryId"]),
            occurrence: count(&start["occurrence"]).unwrap_or_default(),
            near: start
                .get("near")
                .map(|near| (owned(&near["before"]), owned(&near["after"]))),
        }),
    })
}

/// The first thousand skills with the name each shows, both cut to 200 units.
fn labelled(skills: &[Value]) -> Vec<Skill> {
    let cut = |text: &str| crate::mcp_oauth::utf16_prefix(text, 200).to_owned();
    skills
        .iter()
        .take(1_000)
        .filter_map(|skill| {
            let name = cut(skill["name"].as_str()?);
            let label = cut(skill["displayName"].as_str().unwrap_or_default());
            let label = label.trim();
            Some(Skill {
                label: if label.is_empty() { &name } else { label }.to_owned(),
                name,
            })
        })
        .collect()
}

pub async fn search(state: &SharedState, payload: &Value, is_stream: bool) -> Reply {
    let input = match decode(payload) {
        Ok(input) => input,
        Err(message) => return Reply::Exit(crate::rpc::die(message)),
    };
    let providers = if input.skills.is_none() {
        state.orchestrator.providers.status.providers()
    } else {
        Vec::new()
    };
    let (frames, received) = mpsc::channel(2);
    let (exit, ended) = oneshot::channel();
    let finder = state.finder.clone();
    let state = state.clone();
    tokio::spawn(async move {
        let used = finder.clone();
        let sender = is_stream.then_some(frames);
        let result = state
            .read(move |connection| Ok(finder.search(connection, input, &providers, sender)))
            .await;
        let answer = match result {
            Ok(Ok(value)) => Exit::Success { value },
            Ok(Err(error)) => failed(&error),
            Err(error) => failed(&ThreadReadError::Sqlite(error)),
        };
        drop(exit.send(answer));
        used.forget_when_idle().await;
    });
    if is_stream {
        return Reply::FeedThenExit(received, ended);
    }
    Reply::Exit(
        ended
            .await
            .unwrap_or_else(|_| crate::rpc::die("The search stopped")),
    )
}

fn failed(error: &ThreadReadError) -> Exit {
    let cause = match error {
        ThreadReadError::NotFound(thread_id) => json!({
            "_tag": "ProjectionStoreThreadNotFoundError",
            "threadId": thread_id,
            "message": error.to_string(),
        }),
        ThreadReadError::Sqlite(cause) => json!({
            "_tag": "ProjectionStoreReadError",
            "message": cause.to_string(),
        }),
    };
    Exit::Failure {
        cause: vec![CauseReason::Fail {
            error: json!({"_tag": "OrchestrationV2SearchThreadError", "cause": cause}),
        }],
    }
}

/// The newest event of the thread and every thread it shows history of.
fn revision(connection: &Connection, sources: &[String]) -> rusqlite::Result<i64> {
    connection.query_row(
        "WITH RECURSIVE source_threads(thread_id) AS (
           SELECT value FROM json_each(?1)
           UNION
           SELECT json_extract(t.payload_json, '$.forkedFrom.threadId')
           FROM orchestration_v2_projection_threads t
           JOIN source_threads s ON s.thread_id = t.thread_id
           WHERE json_extract(t.payload_json, '$.forkedFrom.type') = 'run'
         )
         SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events
         INDEXED BY idx_orch_events_stream_sequence
         WHERE application_event_version = 2 AND aggregate_kind = 'thread'
           AND stream_id IN (SELECT thread_id FROM source_threads)",
        [json!(sources).to_string()],
        |row| row.get(0),
    )
}

/// The skills the thread's composer offers.
fn provider_skills(providers: &[Value], instance: Option<&str>, cwd: Option<&str>) -> Vec<Skill> {
    let Some(provider) = providers
        .iter()
        .find(|provider| provider["instanceId"].as_str() == instance)
    else {
        return Vec::new();
    };
    provider["workspaceSnapshots"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|snapshot| cwd.is_some() && snapshot["cwd"].as_str() == cwd)
        .and_then(|snapshot| snapshot["skills"].as_array())
        .or_else(|| provider["skills"].as_array())
        .map(|skills| labelled(skills))
        .unwrap_or_default()
}

/// Whether a tool call shows a page or app of its own in the timeline.
fn shows_result(item: &Value) -> bool {
    let name = item["toolName"].as_str().unwrap_or_default();
    let Some(output) = compact_dynamic_tool_output(item.get("output"), Some(name)) else {
        return false;
    };
    let is_render =
        name == "execute" || super::mcp_tools::resolve_t3_tool(Some(name)) == Some("html_render");
    if item["status"] == "completed"
        && is_render
        && output["isError"] != true
        && output.get("htmlRender").is_some()
    {
        return true;
    }
    let app = &output["t3McpApp"];
    let (Some(server), Some(tool)) = (app["server"].as_str(), app["tool"].as_str()) else {
        return false;
    };
    let part = |name: &str| -> String {
        name.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let mut prefix = part(server);
    if server.starts_with("claude.ai ") {
        let words: Vec<&str> = prefix.split('_').filter(|word| !word.is_empty()).collect();
        prefix = words.join("_");
    }
    name == format!("{server}.{tool}") || name == format!("mcp__{prefix}__{}", part(tool))
}

fn render(projection: &Value, context: &Context) -> Vec<Document> {
    let text_of = |item: &Value| item["text"].as_str().unwrap_or_default().to_owned();
    let is_empty_reply = |item: &Value| {
        item["type"] == "assistant_message"
            && text_of(item).trim_matches(matches::is_space).is_empty()
    };
    let items: Vec<&Value> = projection["visibleTurnItems"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| &row["item"])
        .collect();
    // Answers shown inside question cards are no matches of their own.
    let answers: HashMap<String, &Value> = items
        .iter()
        .filter(|item| item["type"] == "user_input_request")
        .filter_map(|item| {
            let request = item["questionAnswer"]["requestId"].as_str()?;
            Some((format!("async-answer:{request}"), &item["runId"]))
        })
        .collect();
    let silent: HashSet<&str> = items
        .iter()
        .filter(|item| is_empty_reply(item))
        .filter_map(|item| item["runId"].as_str())
        .collect();
    // An empty reply's fallback is hidden when its run shows a page or app.
    let embedded: HashSet<&str> = items
        .iter()
        .filter(|item| item["type"] == "dynamic_tool")
        .filter_map(|item| Some((item["runId"].as_str()?, item)))
        .filter(|(run, item)| silent.contains(run) && shows_result(item))
        .map(|(run, _)| run)
        .collect();
    items
        .iter()
        .filter_map(|item| {
            let kind = item["type"].as_str()?;
            let entry_id = item["messageId"].as_str().or_else(|| item["id"].as_str())?;
            let segments = match kind {
                "user_message" if answers.get(entry_id) == Some(&&item["runId"]) => return None,
                "user_message" => {
                    let has_context = item
                        .get("context")
                        .is_some_and(|context| !context.is_null());
                    text::of_user_message(&text_of(item), has_context, context)
                }
                "assistant_message" => {
                    let is_hidden = is_empty_reply(item)
                        && item["runId"]
                            .as_str()
                            .is_some_and(|run| embedded.contains(run));
                    if is_hidden {
                        Vec::new()
                    } else {
                        text::of_reply(&text_of(item), item["streaming"] == true, context)
                    }
                }
                "proposed_plan" => {
                    text::of_plan(item["markdown"].as_str().unwrap_or_default(), context)
                }
                _ => return None,
            };
            Some(Document {
                entry_id: entry_id.to_owned(),
                run_id: item["runId"].clone(),
                segments,
            })
        })
        .collect()
}

impl Finder {
    fn kept(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops the rendered text once nobody has searched for a minute.
    async fn forget_when_idle(&self) {
        let searches = {
            let mut kept = self.kept();
            kept.searches += 1;
            kept.searches
        };
        tokio::time::sleep(IDLE).await;
        let mut kept = self.kept();
        if kept.searches == searches {
            *kept = Kept {
                searches,
                ..Kept::default()
            };
        }
    }

    fn rendered(
        &self,
        connection: &Connection,
        input: &mut Input,
        providers: &[Value],
    ) -> Result<Arc<Rendered>, ThreadReadError> {
        // Every read below sees one state of the database.
        let transaction = connection.unchecked_transaction()?;
        let (cwd, instance) = transaction
            .query_row(
                "SELECT COALESCE(json_extract(t.payload_json, '$.worktreePath'), p.workspace_root),
                   json_extract(t.payload_json, '$.providerInstanceId')
                 FROM orchestration_v2_projection_threads t
                 JOIN projection_projects p ON p.project_id = t.project_id
                 WHERE t.thread_id = ?1 AND t.deleted_at IS NULL AND p.deleted_at IS NULL",
                [&input.thread_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| ThreadReadError::NotFound(input.thread_id.clone()))?;
        let instance = input.provider.take().or(instance);
        let context = Context {
            skills: input
                .skills
                .take()
                .unwrap_or_else(|| provider_skills(providers, instance.as_deref(), cwd.as_deref())),
            cwd,
            is_dark: input.is_dark,
        };
        let skills: Vec<[&str; 2]> = context
            .skills
            .iter()
            .map(|skill| [skill.name.as_str(), skill.label.as_str()])
            .collect();
        let key = json!([input.thread_id, context.cwd, context.is_dark, skills]).to_string();
        let last = self.kept().rendered.clone().filter(|last| last.key == key);
        if let Some(last) = last
            && last.sequence == revision(&transaction, &last.sources)?
        {
            return Ok(last);
        }
        let projection = read_thread_projection(&transaction, &input.thread_id)?;
        let mut sources = vec![input.thread_id.clone()];
        for row in projection["visibleTurnItems"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(source) = row["sourceThreadId"].as_str()
                && !sources.iter().any(|known| known == source)
            {
                sources.push(source.to_owned());
            }
        }
        let sequence = revision(&transaction, &sources)?;
        drop(transaction);
        let rendered = Arc::new(Rendered {
            key,
            sequence,
            sources,
            documents: render(&projection, &context),
        });
        let size: usize = rendered
            .documents
            .iter()
            .flat_map(|document| &document.segments)
            .map(String::len)
            .sum();
        let is_kept = size <= KEPT_BYTES && rendered.documents.len() <= KEPT_DOCUMENTS;
        self.kept().rendered = is_kept.then(|| rendered.clone());
        Ok(rendered)
    }

    /// The complete answer. `frames` receives the first match as soon as it is known, and then
    /// the answer.
    fn search(
        &self,
        connection: &Connection,
        mut input: Input,
        providers: &[Value],
        frames: Option<mpsc::Sender<Vec<Value>>>,
    ) -> Result<Value, ThreadReadError> {
        let rendered = self.rendered(connection, &mut input, providers)?;
        let query = Query::new(&input.query);
        let documents = &rendered.documents;
        let started = input.start.as_ref().and_then(|start| {
            documents
                .iter()
                .position(|doc| doc.entry_id == start.entry_id)
        });
        let occurrence = match (started, &input.start) {
            (Some(at), Some(start)) => match &start.near {
                Some((before, after)) => query.nearest(&documents[at].segments, before, after),
                None => start.occurrence,
            },
            _ => 0,
        };
        let scan = (
            format!("{}\n{}", rendered.key, input.query),
            rendered.sequence,
        );
        let is_near = input
            .start
            .as_ref()
            .is_some_and(|start| start.near.is_some());
        let is_known = !is_near && self.kept().scans.contains(&scan);
        if let Some(frames) = &frames
            && !is_known
            && input.index.is_none()
            && input.offset == 0
        {
            let anchor = started.unwrap_or(0);
            let first = (0..=documents.len()).find_map(|step| {
                let document = documents.get((anchor + step) % documents.len().max(1))?;
                let count = query.count(&document.segments);
                let at = if step == 0 { occurrence } else { 0 };
                (at < count).then_some((document, at))
            });
            if let Some((document, at)) = first {
                let frame = json!({
                    "complete": false,
                    "snapshotSequence": rendered.sequence,
                    "totalMatches": 1,
                    "activeIndex": 0,
                    "match": {"entryId": document.entry_id, "runId": document.run_id, "occurrence": at},
                });
                // Without a listener the search only has to end.
                drop(frames.blocking_send(vec![frame]));
            }
        }
        let counts: Vec<usize> = documents
            .iter()
            .map(|document| query.count(&document.segments))
            .collect();
        {
            let mut kept = self.kept();
            kept.scans.retain(|(key, _)| *key != scan.0);
            kept.scans.push_back(scan);
            if kept.scans.len() > KEPT_SCANS {
                kept.scans.pop_front();
            }
        }
        let answer = answer(&input, &rendered, &counts, started, occurrence);
        if let Some(frames) = frames {
            drop(frames.blocking_send(vec![answer]));
            return Ok(Value::Null);
        }
        Ok(answer)
    }
}

/// `selectMatch` and `resultForSelection`.
fn answer(
    input: &Input,
    rendered: &Rendered,
    counts: &[usize],
    started: Option<usize>,
    occurrence: usize,
) -> Value {
    let total: usize = counts.iter().sum();
    let active = match input.index {
        Some(index) => index.min(total.saturating_sub(1)),
        None if total == 0 => 0,
        None => {
            let from = started.map_or(0, |at| {
                counts[..at].iter().sum::<usize>() + occurrence.min(counts[at])
            });
            let from = if from >= total { 0 } else { from };
            let total = i128::try_from(total).unwrap_or(1);
            let moved = i128::try_from(from).unwrap_or(0) + i128::from(input.offset);
            usize::try_from(moved.rem_euclid(total)).unwrap_or(0)
        }
    };
    let mut entries = Vec::new();
    let mut selected = None;
    let mut before = 0;
    for (document, count) in rendered.documents.iter().zip(counts) {
        if *count == 0 {
            continue;
        }
        if (before..before + count).contains(&active) {
            selected = Some((entries.len(), document, active - before));
        }
        entries.push(json!({
            "entryId": document.entry_id,
            "runId": document.run_id,
            "count": count,
            "startIndex": before,
        }));
        before += count;
    }
    let navigation = match &selected {
        Some((at, ..)) if entries.len() > NAVIGATION => (0..NAVIGATION)
            .map(|step| {
                entries[(at + entries.len() + step - NAVIGATION / 2) % entries.len()].clone()
            })
            .collect(),
        _ => entries,
    };
    json!({
        "snapshotSequence": rendered.sequence,
        "totalMatches": total,
        "activeIndex": active,
        "navigation": navigation,
        "match": selected.map(|(_, document, occurrence)| json!({
            "entryId": document.entry_id,
            "runId": document.run_id,
            "occurrence": occurrence,
        })),
    })
}

#[cfg(test)]
mod differential {
    use super::*;

    #[test]
    #[ignore]
    fn find_differential() {
        let read = |key: &str| std::env::var(key).unwrap();
        let cases: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(read("FIND_CASES")).unwrap()).unwrap();
        let started = std::time::Instant::now();
        let out: Vec<Vec<String>> = cases
            .iter()
            .map(|case| {
                let context = Context {
                    cwd: case["cwd"].as_str().map(str::to_owned),
                    is_dark: case["theme"].as_str().map(|theme| theme == "dark"),
                    skills: labelled(case["skills"].as_array().unwrap()),
                };
                let text = case["text"].as_str().unwrap();
                match case["role"].as_str().unwrap() {
                    "user" => text::of_user_message(text, case["hasContext"] == true, &context),
                    "plan" => text::of_plan(text, &context),
                    _ => text::of_reply(text, case["streaming"] == true, &context),
                }
            })
            .collect();
        eprintln!("{} cases {:?}", cases.len(), started.elapsed());
        std::fs::write(read("FIND_OUT"), serde_json::to_string(&out).unwrap()).unwrap();
    }
}
