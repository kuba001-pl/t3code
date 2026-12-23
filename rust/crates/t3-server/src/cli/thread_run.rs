//! Reading a thread and waiting for its run (`waitForRun`, `readLatestMessages` in
//! `cli/thread.ts`), through the running server's tools.

use std::time::Duration;

use serde_json::{Map, Value, json};

use super::tools::{Tools, line};
use super::{Failure, Outcome};

/// `t3_thread_wait` returns only on a finished run, so a run that stops to ask something is
/// noticed between slices.
const WAIT_SLICE_MS: u64 = 15_000;
const WAKE_GRACE: Duration = Duration::from_secs(10);
const WAKE_POLL: Duration = Duration::from_millis(500);
const READ_PAGE_LIMIT: i64 = 100;
const READ_ITEM_MAX_CHARS: i64 = 20_000;

fn is_terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back"
    )
}

async fn read(tools: &Tools, mut arguments: Value, thread_id: &str) -> Result<Value, Failure> {
    arguments["threadId"] = json!(thread_id);
    tools
        .call("t3_thread_read", arguments, &["thread", "items"])
        .await
}

/// The thread itself, with as little of its timeline as can be asked for.
pub async fn thread(tools: &Tools, thread_id: &str) -> Result<Value, Failure> {
    let page = read(tools, json!({"limit": 1, "runLimit": 1}), thread_id).await?;
    Ok(page["thread"].clone())
}

fn items(page: &mut Value) -> Vec<Value> {
    match page["items"].take() {
        Value::Array(items) => items,
        _ => Vec::new(),
    }
}

/// Every item of one timeline view, oldest first.
async fn timeline(tools: &Tools, thread_id: &str, view: &str) -> Result<Vec<Value>, Failure> {
    let mut found = Vec::new();
    let mut after = json!(-1);
    loop {
        let arguments = json!({
            "view": view,
            "limit": READ_PAGE_LIMIT,
            "maxCharsPerItem": READ_ITEM_MAX_CHARS,
            "runLimit": 1,
            "afterPosition": after,
        });
        let mut page = read(tools, arguments, thread_id).await?;
        found.extend(items(&mut page));
        after = page["nextPosition"].take();
        if page["hasMore"] != true || after.is_null() {
            return Ok(found);
        }
    }
}

/// The latest `count` user and assistant messages, oldest first. Positions count every timeline
/// item, so the read starts near the end and widens while tool items leave too few messages.
pub async fn latest_messages(
    tools: &Tools,
    thread_id: &str,
    count: usize,
) -> Result<(Value, Vec<Value>), Failure> {
    let mut thread = thread(tools, thread_id).await?;
    let mut messages: Vec<Value> = Vec::new();
    // The newest window has no upper bound, so items added since the first read still show.
    let mut end: Option<i64> = None;
    let mut start = thread["itemCount"].as_i64().unwrap_or_default();
    let mut span = i64::try_from(count)
        .unwrap_or(i64::MAX)
        .max(READ_PAGE_LIMIT);
    loop {
        start = start.saturating_sub(span).max(0);
        let mut window = Vec::new();
        let mut after = Some(start - 1);
        while let Some(position) = after {
            let arguments = json!({
                "view": "messages",
                "limit": READ_PAGE_LIMIT,
                "maxCharsPerItem": READ_ITEM_MAX_CHARS,
                "runLimit": 1,
                "afterPosition": position,
            });
            let mut page = read(tools, arguments, thread_id).await?;
            window.extend(items(&mut page).into_iter().filter(|item| {
                (item["type"] == "user_message" || item["type"] == "assistant_message")
                    && end.is_none_or(|end| item["position"].as_i64().is_some_and(|at| at < end))
            }));
            // Only the first read carries pull request previews; later pages leave them out.
            if let (Some(known), Value::Object(newer)) =
                (thread.as_object_mut(), page["thread"].take())
            {
                known.extend(newer);
            }
            after = page["nextPosition"]
                .as_i64()
                .filter(|next| page["hasMore"] == true && end.is_none_or(|end| *next < end - 1));
        }
        window.append(&mut messages);
        messages = window;
        end = Some(start);
        span = span.saturating_mul(2);
        if messages.len() >= count || start == 0 {
            break;
        }
    }
    messages.drain(..messages.len().saturating_sub(count));
    Ok((thread, messages))
}

/// An item's whole text, past the cap of one read.
pub async fn full_text(tools: &Tools, thread_id: &str, item: &Value) -> Result<String, Failure> {
    let rest = |item: &Value| {
        (item["textTruncated"] == true)
            .then(|| item["nextTextOffset"].as_i64())
            .flatten()
    };
    let mut text = item["text"].as_str().unwrap_or_default().to_owned();
    let mut offset = rest(item);
    while let Some(at) = offset {
        let arguments = json!({
            "itemId": item["itemId"],
            "textOffset": at,
            "runLimit": 1,
            "maxCharsPerItem": READ_ITEM_MAX_CHARS,
        });
        let mut page = read(tools, arguments, thread_id).await?;
        let Some(chunk) = items(&mut page)
            .into_iter()
            .find(|candidate| candidate["itemId"] == item["itemId"])
        else {
            break;
        };
        text.push_str(chunk["text"].as_str().unwrap_or_default());
        offset = rest(&chunk);
    }
    Ok(text)
}

/// The run's last assistant message, or its last error.
async fn result_text(
    tools: &Tools,
    thread_id: &str,
    run_id: &str,
    kind: &str,
) -> Result<Option<String>, Failure> {
    let view = if kind == "assistant_message" {
        "messages"
    } else {
        "activity"
    };
    let items = timeline(tools, thread_id, view).await?;
    let last = items
        .iter()
        .rfind(|item| item["runId"] == run_id && item["type"] == kind);
    match last {
        Some(item) => full_text(tools, thread_id, item).await.map(Some),
        None => Ok(None),
    }
}

/// The latest run's last error, once it ended without completing.
pub async fn latest_error(tools: &Tools, thread: &Value) -> Result<Option<String>, Failure> {
    let text = |key: &str| thread[key].as_str();
    match (text("status"), text("latestRunId"), text("threadId")) {
        (Some(status), Some(run_id), Some(thread_id))
            if status != "completed" && is_terminal(status) =>
        {
            result_text(tools, thread_id, run_id, "error").await
        }
        _ => Ok(None),
    }
}

/// How a wait ended; `None` when the thread waits for an answer.
type Ended = Option<Settled>;

#[derive(Clone)]
struct Settled {
    run_id: Option<String>,
    status: String,
    output: Option<Value>,
}

impl Settled {
    fn of(waited: &Value) -> Self {
        Self {
            run_id: waited["runId"].as_str().map(str::to_owned),
            status: waited["status"].as_str().unwrap_or_default().to_owned(),
            output: waited.get("output").cloned(),
        }
    }
}

async fn wait(tools: &Tools, arguments: Value) -> Result<Value, Failure> {
    tools
        .call("t3_thread_wait", arguments, &["status", "timedOut"])
        .await
}

/// Whether the thread has nothing left to do, not even delegated or background work.
pub async fn is_idle(tools: &Tools, thread_id: &str) -> Result<bool, Failure> {
    let arguments =
        json!({"threadId": thread_id, "timeoutMs": 1, "untilDelegatedWorkSettled": true});
    Ok(wait(tools, arguments).await?["timedOut"] != true)
}

/// The runs after `run_id`, and whether one holds a message someone sent: background work wakes a
/// run with a notification, so such a run is another request and its reply is not this one's.
async fn runs_after(
    tools: &Tools,
    thread_id: &str,
    run_id: &str,
) -> Result<(Vec<Value>, bool), Failure> {
    let mut page = read(tools, json!({"limit": 1, "runLimit": 50}), thread_id).await?;
    let Value::Array(runs) = page["recentRuns"].take() else {
        return Ok((Vec::new(), true));
    };
    let Some(own) = runs.iter().find(|run| run["runId"] == run_id) else {
        return Ok((Vec::new(), true));
    };
    let own = own["ordinal"].as_i64();
    let later: Vec<Value> = runs
        .into_iter()
        .filter(|run| run["ordinal"].as_i64() > own)
        .collect();
    if later.is_empty() {
        return Ok((later, false));
    }
    let messages = timeline(tools, thread_id, "messages").await?;
    let sent = messages.iter().any(|item| {
        item["type"] == "user_message" && later.iter().any(|run| run["runId"] == item["runId"])
    });
    Ok((later, sent))
}

/// A provider records the run that background work wakes only after that work has ended, so the
/// thread briefly looks settled in between.
async fn wake_recorded(tools: &Tools, thread_id: &str, run_id: &str) -> Result<bool, Failure> {
    let mut waited = Duration::ZERO;
    while waited < WAKE_GRACE {
        tokio::time::sleep(WAKE_POLL).await;
        let (later, sent) = runs_after(tools, thread_id, run_id).await?;
        if sent {
            return Ok(false);
        }
        if !later.is_empty() {
            return Ok(true);
        }
        waited += WAKE_POLL;
    }
    Ok(false)
}

async fn has_pending_request(tools: &Tools, thread_id: &str) -> Result<bool, Failure> {
    let thread = thread(tools, thread_id).await?;
    Ok(thread["pendingRequestCount"].as_i64().unwrap_or_default() > 0)
}

/// `waitForRun`: waits for this exact run, following a restart to its continuation. With
/// `follow_wakes`, a completed run is followed to the runs its background work wakes, as long as
/// no one else sends to the thread.
async fn wait_for_run(
    tools: &Tools,
    thread_id: &str,
    run_id: &str,
    follow_wakes: bool,
) -> Result<Ended, Failure> {
    let slice =
        |timeout: u64| json!({"threadId": thread_id, "runId": run_id, "timeoutMs": timeout});
    let own = loop {
        let waited = wait(tools, slice(WAIT_SLICE_MS)).await?;
        if waited["timedOut"] != true {
            break Settled::of(&waited);
        }
        // A request on this run, or on one it is queued behind, blocks it until someone answers.
        if has_pending_request(tools, thread_id).await? {
            // The count is thread-wide: if this run has ended since, a later run asks.
            let again = wait(tools, slice(1)).await?;
            if again["timedOut"] == true {
                return Ok(None);
            }
            break Settled::of(&again);
        }
    };
    if !follow_wakes || own.status != "completed" {
        return Ok(Some(own));
    }
    let final_run = own.run_id.clone().unwrap_or_else(|| run_id.to_owned());
    let mut work_outlived_run = false;
    loop {
        let mut arguments = slice(WAIT_SLICE_MS);
        arguments["untilDelegatedWorkSettled"] = json!(true);
        let waited = wait(tools, arguments).await?;
        // A later run can submit the result the asked run owes, so it is read again.
        let settled = Settled {
            output: waited.get("output").cloned().or_else(|| own.output.clone()),
            ..own.clone()
        };
        let (later, sent) = runs_after(tools, thread_id, &final_run).await?;
        if sent {
            return Ok(Some(settled));
        }
        if waited["timedOut"] != true {
            // The thread's latest finished run, whoever sent it.
            let result = &waited["resultRun"];
            if result.is_object() && later.iter().any(|run| run["runId"] == result["runId"]) {
                // A run that work woke was not asked for the result; the run before it holds it.
                return Ok(Some(Settled {
                    output: settled.output,
                    ..Settled::of(result)
                }));
            }
            if !work_outlived_run {
                return Ok(Some(settled));
            }
            let running = |run: &Value| !is_terminal(run["status"].as_str().unwrap_or_default());
            if later.iter().any(running)
                || (later.is_empty() && wake_recorded(tools, thread_id, &final_run).await?)
            {
                continue;
            }
            return Ok(Some(settled));
        }
        work_outlived_run = true;
        // Earlier runs have ended, so the request is on a run this one's work woke.
        if has_pending_request(tools, thread_id).await? {
            return Ok(None);
        }
    }
}

/// `finishRun`: waits and prints the reply. With `json` the result always reaches stdout, so a
/// script keeps the thread's ID even when the run fails.
pub async fn finish(
    tools: &Tools,
    thread_id: &str,
    run_id: &str,
    json: bool,
    follow_wakes: bool,
) -> Outcome {
    let ended = wait_for_run(tools, thread_id, run_id, follow_wakes).await?;
    let run_id = ended
        .as_ref()
        .and_then(|ended| ended.run_id.as_deref())
        .unwrap_or(run_id);
    let status = ended.as_ref().map_or("waiting", |ended| &ended.status);
    let text = async |kind: &str| result_text(tools, thread_id, run_id, kind).await;
    let (reply, error) = match status {
        "completed" => (text("assistant_message").await?, None),
        "waiting" => (None, None),
        _ => (None, text("error").await?),
    };
    if json {
        let mut result = Map::new();
        result.insert("threadId".into(), json!(thread_id));
        result.insert("runId".into(), json!(run_id));
        result.insert("status".into(), json!(status));
        result.insert("reply".into(), json!(reply));
        result.insert("error".into(), json!(error));
        if let Some(output) = ended.as_ref().and_then(|ended| ended.output.clone()) {
            result.insert("output".into(), output);
        }
        println!("{}", Value::Object(result));
    } else if let Some(reply) = reply {
        println!("{reply}");
    }
    match status {
        "completed" => Ok(()),
        // Its own code tells a script "needs a human" apart from a failed run.
        "waiting" => Err(Failure::Line {
            message: format!(
                "Thread {thread_id} is waiting for an answer. Open it in T3 Code to respond."
            ),
            code: 2,
        }),
        _ => {
            let reason = error.map_or(".".to_owned(), |error| format!(": {error}"));
            Err(line(format!(
                "Thread {thread_id} stopped with status {status}{reason}"
            )))
        }
    }
}
