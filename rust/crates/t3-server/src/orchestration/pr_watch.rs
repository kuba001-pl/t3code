//! The pull request watch commands (`thread.pull-request.watch`, `thread.pull-request-watch.sync`,
//! `thread.pull-request-watch.checks-reopen`) and the link snapshot sync
//! (`thread.pull-request-link.sync`), folded like T3's `Orchestrator`.

use rusqlite::Connection;
use serde_json::{Value, json};

use super::engine::{Plan, Refusal};
use super::mutations::{Cmd, canonical_thread, load_thread, runs};
use super::sink::Event;
use super::str_field;

pub const COMMANDS: &[&str] = &[
    "thread.pull-request.watch",
    "thread.pull-request-watch.sync",
    "thread.pull-request-watch.checks-reopen",
    "thread.pull-request-link.sync",
];

fn refuse<T>(message: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal(message.into()))
}

fn is_null(value: &Value, key: &str) -> bool {
    value.get(key).is_none_or(Value::is_null)
}

fn key_of(link: &Value) -> (String, String, i64) {
    (
        str_field(link, "host")
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        str_field(link, "repository")
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        link["number"].as_i64().unwrap_or_default(),
    )
}

fn links_of(thread: &Value) -> Vec<Value> {
    thread
        .get("pullRequests")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn dismissed(link: &Value) -> bool {
    str_field(link, "source") == Some("stack-dismissed")
}

/// `withPullRequestWatch`.
fn with_watch(link: &Value, watch: Option<Value>) -> Value {
    let mut link = link.clone();
    let Value::Object(object) = &mut link else {
        return link;
    };
    let previous = object.remove("watch");
    let ended = object.remove("endedWatch");
    match watch {
        Some(watch) => {
            object.insert("watch".into(), watch);
        }
        None => {
            if let Some(ended) = previous.or(ended) {
                object.insert("endedWatch".into(), ended);
            }
        }
    }
    link
}

/// `withUntil`.
fn with_until(mut watch: Value, until: Option<&str>) -> Value {
    let current = str_field(&watch, "until").unwrap_or("checks").to_owned();
    match until {
        None => watch,
        Some(until) if until == current => watch,
        Some("merged") => {
            watch["until"] = json!("merged");
            watch
        }
        Some(_) => {
            if let Value::Object(object) = &mut watch {
                object.remove("until");
            }
            watch
        }
    }
}

fn without_checks_answer(mut watch: Value) -> Value {
    if let Value::Object(object) = &mut watch {
        object.remove("checksPending");
    }
    watch
}

/// `syncedPullRequestWatch`.
fn synced_watch(existing: Option<&Value>, cmd: &Cmd<'_>) -> Option<Value> {
    let watch = cmd.value.get("watch").filter(|w| !w.is_null())?;
    let until = existing
        .and_then(|w| str_field(w, "until"))
        .unwrap_or("checks");
    let watch = with_until(watch.clone(), Some(until));
    if cmd.value.get("checksPendingBefore").is_none()
        || existing.is_some_and(|w| w.get("checksPending").is_some())
    {
        return Some(watch);
    }
    Some(without_checks_answer(watch))
}

/// A fresh watch, carrying what the last watch already told (`thread.pull-request.watch`).
fn new_watch(existing: &Value, cmd: &Cmd<'_>, started_at: &str) -> Value {
    let ended = existing.get("endedWatch").filter(|e| !e.is_null());
    let mut watch = serde_json::Map::new();
    watch.insert("startedAt".into(), json!(started_at));
    watch.insert("headSha".into(), Value::Null);
    watch.insert("failedChecks".into(), json!([]));
    watch.insert("passed".into(), json!(false));
    watch.insert("passedChecks".into(), json!([]));
    watch.insert("conflicting".into(), json!(false));
    if let Some(ended) = ended {
        for key in [
            "headSha",
            "failedChecks",
            "passed",
            "passedChecks",
            "conflicting",
            "rebaseRequired",
        ] {
            match ended.get(key) {
                Some(value) => {
                    watch.insert(key.into(), value.clone());
                }
                None => {
                    watch.remove(key);
                }
            }
        }
    }
    match ended {
        Some(ended) => match ended.get("awaitingBaseline") {
            Some(value) => {
                watch.insert("awaitingBaseline".into(), value.clone());
            }
            None => {}
        },
        None => {
            watch.insert("awaitingBaseline".into(), json!("all"));
        }
    }
    for key in ["owedChecks", "awaitingApproval", "approvalAnnounced"] {
        if let Some(value) = ended.and_then(|e| e.get(key)) {
            watch.insert(key.into(), value.clone());
        }
    }
    let pending = match cmd.bool("checksPending") {
        Some(pending) => pending,
        None => {
            str_field(&existing["snapshot"], "checksState") == Some("pending")
                || ended.is_some_and(|e| e["checksPending"] == json!(true))
        }
    };
    if pending {
        watch.insert("checksPending".into(), json!(true));
    }
    if let Some(value) = ended.and_then(|e| e.get("checksAwaitedSince")) {
        watch.insert("checksAwaitedSince".into(), value.clone());
    }
    watch.insert("remarksThrough".into(), json!(started_at));
    watch.insert("remarkIds".into(), json!([]));
    watch.insert("wakes".into(), json!(0));
    Value::Object(watch)
}

fn thread_event(thread_id: &str, kind: &'static str, now: &str, thread: Value) -> Event {
    let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
    Event::new(thread_id, kind, now, canonical_thread(thread)).instance(instance.as_deref())
}

/// The refusals T3 makes before folding a watch start.
fn refuse_watch_start(
    connection: &Connection,
    cmd: &Cmd<'_>,
    thread: &Value,
) -> Result<(), Refusal> {
    let tid = cmd.thread_id;
    let subagent = str_field(&thread["lineage"], "relationshipToParent") == Some("subagent");
    if subagent && str_field(thread, "creationSource") == Some("provider") {
        return refuse(
            "This subagent is run by its provider and cannot take messages. Message the parent thread instead.",
        );
    }
    if str_field(thread, "settledOverride") == Some("settled")
        || !is_null(thread, "settledAt")
        || !is_null(thread, "archivedAt")
    {
        return refuse(format!(
            "Thread {tid} is settled or archived and cannot watch pull requests."
        ));
    }
    if subagent {
        return refuse(format!(
            "Thread {tid} is a subagent; its parent thread watches pull requests."
        ));
    }
    if str_field(&cmd.value["link"], "source") == Some("agent") {
        let all = runs(connection, tid)?;
        if let Some(latest) = super::commands::latest_executed_run(&all)
            && let Some(run_id) = str_field(latest, "id")
            && super::steer::stop_reached(connection, tid, run_id)?
        {
            return refuse(format!("Thread {tid} was stopped."));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
pub fn decide(connection: &Connection, cmd: &Cmd<'_>, now: &str) -> Result<Plan, Refusal> {
    let tid = cmd.thread_id;
    let thread = load_thread(connection, tid)?;
    if !is_null(&thread, "deletedAt") {
        return refuse(format!("Thread {tid} is deleted."));
    }
    let watching = cmd.bool("watching") == Some(true);
    if cmd.kind == "thread.pull-request.watch" && watching {
        refuse_watch_start(connection, cmd, &thread)?;
    }
    let linked = links_of(&thread);
    let mut plan = Plan::default();
    match cmd.kind {
        "thread.pull-request-watch.checks-reopen" => {
            if !linked
                .iter()
                .any(|link| link["watch"].get("checksPending").is_some())
            {
                return Ok(plan);
            }
            let mut next = thread.clone();
            next["pullRequests"] = Value::Array(
                linked
                    .iter()
                    .map(|link| match link.get("watch") {
                        Some(watch) if watch.get("checksPending").is_some() => {
                            let mut link = link.clone();
                            link["watch"] = without_checks_answer(watch.clone());
                            link
                        }
                        _ => link.clone(),
                    })
                    .collect(),
            );
            plan.events.push(thread_event(
                tid,
                "thread.pull-request-synced",
                now,
                next,
            ));
            Ok(plan)
        }
        "thread.pull-request-link.sync" => {
            let key = key_of(cmd.value);
            let Some(index) = linked.iter().position(|link| key_of(link) == key) else {
                return Ok(plan);
            };
            let (links, index) = fold_duplicates(&linked, index);
            let mut link = links[index].clone();
            link["host"] = json!(key.0);
            link["repository"] = json!(key.1);
            if let Some(url) = cmd.str("url") {
                link["url"] = json!(url);
            }
            link["snapshot"] = cmd.value.get("snapshot").cloned().unwrap_or(Value::Null);
            link["stack"] = cmd.value.get("stack").cloned().unwrap_or(Value::Null);
            let mut next_links = links.clone();
            next_links[index] = link.clone();
            let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
            plan.events.push(
                Event::new(tid, "thread.pull-request-link-updated", now, link)
                    .instance(instance.as_deref()),
            );
            Ok(plan)
        }
        _ => {
            let key = key_of(cmd.value);
            let visible = |link: &Value| !dismissed(link) && key_of(link) == key;
            let is_watch = cmd.kind == "thread.pull-request.watch";
            let current = linked.iter().find(|link| visible(link));
            if is_watch
                && watching
                && let Some(expected) = cmd.value.get("expectedEndedWatch")
                && let Some(current) = current
                && is_null(current, "watch")
                && current["endedWatch"]
                    .get("startedAt")
                    .cloned()
                    .unwrap_or(Value::Null)
                    != *expected
            {
                return Ok(thread_plan(tid, now, thread));
            }
            let link_cmd = cmd.value.get("link").filter(|l| l.is_object());
            let added = is_watch && watching && link_cmd.is_some() && current.is_none();
            let links: Vec<Value> = if added {
                let link_cmd = link_cmd.expect("link");
                let earlier = linked.iter().find(|link| key_of(link) == key);
                let mut link = json!({
                    "host": key.0,
                    "repository": key.1,
                    "number": key.2,
                    "url": link_cmd["url"],
                });
                if let Some(web) = link_cmd
                    .get("repositoryWebUrl")
                    .or_else(|| earlier.and_then(|e| e.get("repositoryWebUrl")))
                {
                    link["repositoryWebUrl"] = web.clone();
                }
                link["source"] = link_cmd["source"].clone();
                link["linkedAt"] = json!(now);
                link["snapshot"] = Value::Null;
                link["stack"] = Value::Null;
                if let Some(ended) = earlier.and_then(|e| e.get("endedWatch")) {
                    link["endedWatch"] = ended.clone();
                }
                let mut next: Vec<Value> = linked
                    .iter()
                    .filter(|l| key_of(l) != key)
                    .cloned()
                    .collect();
                next.push(link);
                next
            } else {
                linked.clone()
            };
            let Some(index) = links.iter().position(|link| visible(link)) else {
                return if is_watch {
                    Ok(thread_plan(tid, now, thread))
                } else {
                    Ok(plan)
                };
            };
            let existing = &links[index];
            let existing_watch = existing.get("watch");
            // T3 compares by identity: a sync for the watch it names always replaces it.
            let (watch, changed) = if is_watch {
                let watch = if watching {
                    let base = existing_watch
                        .cloned()
                        .unwrap_or_else(|| new_watch(existing, cmd, now));
                    Some(with_until(base, cmd.str("until")))
                } else {
                    None
                };
                let changed = watch.as_ref() != existing_watch;
                (watch, changed)
            } else if existing_watch.is_some()
                && existing_watch.and_then(|w| w.get("startedAt")) == cmd.value.get("startedAt")
            {
                (synced_watch(existing_watch, cmd), true)
            } else {
                (existing_watch.cloned(), false)
            };
            if !changed && !added {
                return if is_watch {
                    Ok(thread_plan(tid, now, thread))
                } else {
                    Ok(plan)
                };
            }
            let final_watch = if !is_watch && watch.is_none() {
                cmd.value.get("endedWatch").filter(|e| !e.is_null())
            } else {
                None
            };
            let mut link = existing.clone();
            if let Some(final_watch) = final_watch {
                link["watch"] = final_watch.clone();
            }
            let link = with_watch(&link, watch);
            let mut next_links = links.clone();
            next_links[index] = link.clone();
            let mut next = thread.clone();
            next["pullRequests"] = Value::Array(next_links);
            if is_watch {
                next["updatedAt"] = json!(now);
                plan.events.push(thread_event(
                    tid,
                    "thread.pull-request-synced",
                    now,
                    next,
                ));
            } else {
                let instance = str_field(&thread, "providerInstanceId").map(str::to_owned);
                plan.events.push(
                    Event::new(tid, "thread.pull-request-link-updated", now, link)
                        .instance(instance.as_deref()),
                );
            }
            Ok(plan)
        }
    }
}

/// An unchanged `thread.pull-request.watch` still reports the thread.
fn thread_plan(tid: &str, now: &str, thread: Value) -> Plan {
    Plan {
        events: vec![thread_event(tid, "thread.pull-request-synced", now, thread)],
        effects: Vec::new(),
    }
}

/// `foldDuplicatesInto`: one link stands for every spelling of its key.
fn fold_duplicates(links: &[Value], index: usize) -> (Vec<Value>, usize) {
    let key = key_of(&links[index]);
    let duplicates: Vec<usize> = (0..links.len())
        .filter(|i| *i != index && key_of(&links[*i]) == key)
        .collect();
    if duplicates.is_empty() {
        return (links.to_vec(), index);
    }
    let group: Vec<usize> = std::iter::once(index).chain(duplicates.iter().copied()).collect();
    let kept = group
        .iter()
        .copied()
        .find(|i| !dismissed(&links[*i]))
        .unwrap_or(index);
    let kept_watch = links[kept].get("watch").cloned();
    let watch = kept_watch.clone().or_else(|| {
        group
            .iter()
            .find_map(|i| links[*i].get("watch").cloned())
    });
    let survivor = if watch == kept_watch {
        links[kept].clone()
    } else {
        with_watch(&links[kept], watch)
    };
    let mut out = Vec::new();
    let mut at = 0;
    for (i, link) in links.iter().enumerate() {
        if i == index {
            at = out.len();
            out.push(survivor.clone());
        } else if !duplicates.contains(&i) {
            out.push(link.clone());
        }
    }
    (out, at)
}

/// `applyThreadPullRequestLinkUpdate`: the stored thread with one link replaced.
pub fn apply_link_update(thread: &mut Value, updated: &Value) {
    let key = key_of(updated);
    let mut replaced = false;
    let links: Vec<Value> = links_of(thread)
        .into_iter()
        .filter_map(|link| {
            if key_of(&link) != key {
                return Some(link);
            }
            if replaced {
                return None;
            }
            replaced = true;
            Some(updated.clone())
        })
        .collect();
    thread["pullRequests"] = Value::Array(links);
}
