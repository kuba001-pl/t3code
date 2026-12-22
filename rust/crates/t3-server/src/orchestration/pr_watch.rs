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

/// `thread.pull-request.sync`: discovery's branch pull request, refused when the thread, its
/// project or (for a replacement) anything about it changed after the snapshot discovery read.
pub fn decide_branch_sync(
    connection: &Connection,
    cmd: &Cmd<'_>,
    now: &str,
) -> Result<Plan, Refusal> {
    use rusqlite::OptionalExtension;
    let tid = cmd.thread_id;
    let thread = load_thread(connection, tid)?;
    if !is_null(&thread, "deletedAt") {
        return refuse(format!("Thread {tid} is deleted."));
    }
    if !is_null(&thread, "archivedAt") {
        return refuse(format!("Thread {tid} is archived."));
    }
    let project_id = cmd.str("projectId").unwrap_or_default();
    let workspace_root: Option<String> = connection
        .query_row(
            "SELECT workspace_root FROM projection_projects
             WHERE project_id = ?1 AND deleted_at IS NULL",
            [project_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| Refusal(error.to_string()))?;
    let expected = cmd.value.get("expected").cloned().unwrap_or(Value::Null);
    let replaces = cmd.value.get("linkedPullRequest").is_some();
    let current_sequence = if replaces {
        super::sink::latest_thread_sequence(connection, tid)
            .map_err(|error| Refusal(error.to_string()))?
    } else {
        0
    };
    let field = |value: &Value, key: &str| value.get(key).cloned().unwrap_or(Value::Null);
    if workspace_root.as_deref() != expected["workspaceRoot"].as_str()
        || (replaces && current_sequence > cmd.value["snapshotSequence"].as_i64().unwrap_or(0))
        || str_field(&thread, "projectId") != Some(project_id)
        || field(&thread, "branch") != expected["branch"]
        || field(&thread, "worktreePath") != expected["worktreePath"]
        || field(&thread, "linkedPullRequest") != expected["linkedPullRequest"]
        || field(&thread, "branchPullRequest") != expected["branchPullRequest"]
    {
        return refuse(format!(
            "Thread {tid} changed before pull request discovery."
        ));
    }
    let mut next = thread.clone();
    next["branchPullRequest"] = cmd
        .value
        .get("branchPullRequest")
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(replacement) = cmd.value.get("linkedPullRequest") {
        let existing = crate::orchestration::shell::thread_pull_requests(&thread);
        let existing = existing.as_array().cloned().unwrap_or_default();
        let legacy_key = |linked: &Value| {
            let url = str_field(linked, "url").unwrap_or_default();
            let (host, repository) =
                crate::orchestration::shell::legacy_pull_request_key(linked, url);
            (
                host,
                repository,
                linked["number"].as_i64().unwrap_or_default(),
            )
        };
        let previous = thread
            .get("linkedPullRequest")
            .filter(|l| !l.is_null())
            .map(legacy_key);
        let added = (!replacement.is_null()).then(|| legacy_key(replacement));
        let mut links: Vec<Value> = existing
            .iter()
            .filter(|link| {
                let key = key_of(link);
                previous.as_ref() != Some(&key) && added.as_ref() != Some(&key)
            })
            .cloned()
            .collect();
        if let Some(key) = added {
            let prior = existing.iter().find(|link| key_of(link) == key);
            let mut link = json!({
                "host": key.0,
                "repository": key.1,
                "number": key.2,
                "url": str_field(replacement, "url").unwrap_or_default(),
                "source": "manual",
                "linkedAt": now,
                "snapshot": null,
                "stack": null,
            });
            if let Some(web) = prior.and_then(|p| p.get("repositoryWebUrl")) {
                link["repositoryWebUrl"] = web.clone();
            }
            if let Some(ended) = prior
                .and_then(|p| p.get("endedWatch"))
                .filter(|e| !e.is_null())
            {
                link["endedWatch"] = ended.clone();
            }
            links.push(with_watch(
                &link,
                prior.and_then(|p| p.get("watch")).cloned(),
            ));
        }
        next["linkedPullRequest"] = replacement.clone();
        next["pullRequests"] = Value::Array(links);
    }
    Ok(Plan {
        events: vec![thread_event(tid, "thread.pull-request-synced", now, next)],
        ..Plan::default()
    })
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
        Some(ended) => {
            if let Some(value) = ended.get("awaitingBaseline") {
                watch.insert("awaitingBaseline".into(), value.clone());
            }
        }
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

fn is_subagent(thread: &Value) -> bool {
    str_field(&thread["lineage"], "relationshipToParent") == Some("subagent")
}

pub const SUBAGENT_READ_ONLY: &str = "This subagent is run by its provider and cannot take messages. Message the parent thread instead.";

/// `refuseNativeSubagentMessage`: a provider owns its subagents' conversations.
pub fn refuse_native_subagent(thread: &Value) -> Result<(), Refusal> {
    if is_subagent(thread) && str_field(thread, "creationSource") == Some("provider") {
        return refuse(SUBAGENT_READ_ONLY);
    }
    Ok(())
}

/// The refusals T3 makes before folding a watch start.
fn refuse_watch_start(
    connection: &Connection,
    cmd: &Cmd<'_>,
    thread: &Value,
) -> Result<(), Refusal> {
    let tid = cmd.thread_id;
    refuse_native_subagent(thread)?;
    if str_field(thread, "settledOverride") == Some("settled")
        || !is_null(thread, "settledAt")
        || !is_null(thread, "archivedAt")
    {
        return refuse(format!(
            "Thread {tid} is settled or archived and cannot watch pull requests."
        ));
    }
    if is_subagent(thread) {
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
            plan.events
                .push(thread_event(tid, "thread.pull-request-synced", now, next));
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
            let Some(index) = links.iter().position(visible) else {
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
                plan.events
                    .push(thread_event(tid, "thread.pull-request-synced", now, next));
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

/// `pullRequestSnapshotEndsWatch`: merged, or closed since the watch began.
fn snapshot_ends_watch(snapshot: &Value, started_at: &Value) -> bool {
    let ms = |value: &Value| value.as_str().and_then(crate::time::parse_iso);
    match str_field(snapshot, "state") {
        Some("merged") => true,
        Some("closed") => matches!(
            (ms(&snapshot["syncedAt"]), ms(started_at)),
            (Some(synced), Some(started)) if synced >= started
        ),
        _ => false,
    }
}

/// `dispatchPullRequestWatchSync`: the watch reactor's record of what one read saw, for one or
/// more of a thread's pull requests, with the wake it sends. Rechecked under the thread's lock;
/// the watch is recorded first so the wake's events carry it.
pub fn decide_sync(
    connection: &Connection,
    cmd: &Cmd<'_>,
    now: &str,
    live: &[String],
    settings: &serde_json::Map<String, Value>,
) -> Result<Plan, Refusal> {
    let tid = cmd.thread_id;
    let thread = load_thread(connection, tid)?;
    let wake = cmd.value.get("wake").filter(|w| w.is_object());
    let mut primary = cmd.value.clone();
    if let Value::Object(object) = &mut primary {
        object.remove("others");
        object.remove("wake");
    }
    let mut entries = vec![(
        primary,
        wake.and_then(|w| w.get("includesRemarks")).cloned(),
    )];
    for other in cmd
        .value
        .get("others")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let mut entry = json!({
            "type": cmd.kind,
            "commandId": cmd.value["commandId"],
            "threadId": tid,
        });
        let mut includes = None;
        if let (Some(target), Some(fields)) = (entry.as_object_mut(), other.as_object()) {
            for (key, value) in fields {
                if key == "includesRemarks" {
                    includes = Some(value.clone());
                } else {
                    target.insert(key.clone(), value.clone());
                }
            }
        }
        entries.push((entry, includes));
    }
    let linked = links_of(&thread);
    let link_of = |entry: &Value| {
        let key = key_of(entry);
        linked
            .iter()
            .find(|link| !dismissed(link) && key_of(link) == key)
            .cloned()
    };
    let subagent = str_field(&thread["lineage"], "relationshipToParent") == Some("subagent");
    let inactive = !is_null(&thread, "archivedAt")
        || str_field(&thread, "settledOverride") == Some("settled")
        || !is_null(&thread, "settledAt")
        || matches!(
            str_field(&thread["handoff"], "state"),
            Some("departing" | "departed")
        )
        || (subagent && str_field(&thread, "creationSource") == Some("provider"));
    let monitor = wake.is_some_and(|w| w["notification"]["source"]["kind"] == "monitor");
    let outdated: Vec<bool> = entries
        .iter()
        .map(|(entry, _)| {
            monitor
                && !is_null(entry, "watch")
                && snapshot_ends_watch(
                    &link_of(entry).map_or(Value::Null, |l| l["snapshot"].clone()),
                    &entry["startedAt"],
                )
        })
        .collect();
    let moved = entries.iter().any(|(entry, _)| {
        link_of(entry).and_then(|link| link["watch"].get("startedAt").cloned())
            != Some(entry["startedAt"].clone())
    });
    if moved || (wake.is_some() && inactive) || (entries.len() > 1 && outdated.iter().any(|o| *o)) {
        return refuse("The pull request watch ended or its thread settled while it was read.");
    }
    let mut plan = Plan::default();
    let mut updated_links = Vec::new();
    for (entry, _) in &entries {
        let decided = decide(connection, &Cmd::new(entry, tid), now)?;
        for event in &decided.events {
            if event.kind == "thread.pull-request-link-updated" {
                updated_links.push(event.payload.clone());
            }
        }
        plan.events.extend(decided.events);
        plan.effects.extend(decided.effects);
    }
    let Some(wake) = wake else {
        return Ok(plan);
    };
    if outdated[0] {
        return Ok(plan);
    }
    let sections = wake.get("sections").and_then(Value::as_array);
    let stamps: Vec<Value> = entries
        .iter()
        .enumerate()
        .map(|(index, (entry, includes))| {
            let key = key_of(entry);
            let mut stamp = serde_json::Map::new();
            stamp.insert("host".into(), json!(key.0));
            stamp.insert("repository".into(), json!(key.1));
            stamp.insert("number".into(), json!(key.2));
            stamp.insert("watchStartedAt".into(), entry["startedAt"].clone());
            stamp.insert(
                "headSha".into(),
                if includes.as_ref() == Some(&json!(true)) {
                    Value::Null
                } else {
                    entry["watch"]
                        .get("headSha")
                        .cloned()
                        .unwrap_or(Value::Null)
                },
            );
            if is_null(entry, "watch") {
                stamp.insert("watchEnded".into(), json!(true));
            }
            if entries.len() > 1
                && let Some(section) = sections.and_then(|s| s.get(index))
            {
                stamp.insert("section".into(), section.clone());
            }
            Value::Object(stamp)
        })
        .collect();
    let mut notification = wake["notification"].clone();
    if monitor {
        let mut source = json!({"kind": "monitor", "pullRequest": stamps[0]});
        if stamps.len() > 1 {
            source["otherPullRequests"] = json!(stamps[1..]);
        }
        notification["source"] = source;
    }
    let message: t3_protocol::commands::MessageDispatch = serde_json::from_value(json!({
        "type": "message.dispatch",
        "commandId": cmd.value["commandId"],
        "threadId": tid,
        "messageId": wake["messageId"],
        "text": wake["text"],
        "notification": notification,
        "attachments": [],
        "dispatchMode": {"type": "queue_after_active"},
        "createdBy": "agent",
        "creationSource": "server",
    }))
    .map_err(|error| Refusal(error.to_string()))?;
    let queued = super::commands::decide_message_dispatch(connection, &message, live, settings)?;
    // The message's thread events were read before the watch was recorded; carry it.
    for mut event in queued.events {
        if event.kind.starts_with("thread.")
            && event.payload["id"] == thread["id"]
            && event.payload.get("pullRequests").is_some()
        {
            for link in &updated_links {
                apply_link_update(&mut event.payload, link);
            }
        }
        plan.events.push(event);
    }
    plan.effects.extend(queued.effects);
    Ok(plan)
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
    let group: Vec<usize> = std::iter::once(index)
        .chain(duplicates.iter().copied())
        .collect();
    let kept = group
        .iter()
        .copied()
        .find(|i| !dismissed(&links[*i]))
        .unwrap_or(index);
    let kept_watch = links[kept].get("watch").cloned();
    let watch = kept_watch
        .clone()
        .or_else(|| group.iter().find_map(|i| links[*i].get("watch").cloned()));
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
