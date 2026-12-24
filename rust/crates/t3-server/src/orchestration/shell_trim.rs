//! Smaller shells for clients that ask (`ShellStream.ts`): snapshots can leave out idle subagent
//! children and all but the newest settled threads, which clients then read with `getThreadFamily`
//! and `getOlderSettledThreads`.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use super::shell::{latest_application_sequence, read_active_thread_shells, read_shell_snapshot};
use super::{date_ms, str_field};

const NEWEST_SETTLED_KEPT: usize = 25;

/// `ShellSubscriberOptions`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Trims {
    pub idle_subagents: bool,
    pub older_settled: bool,
}

impl Trims {
    pub fn any(self) -> bool {
        self.idle_subagents || self.older_settled
    }
}

/// `ActiveShellIndexEntry`: what the trims read about an active thread without building its shell.
/// It does not tell workflow steps apart, so they count as settled threads here, as in Node.
struct IndexRow {
    id: String,
    project_id: String,
    is_subagent: bool,
    parent_id: Option<String>,
    root_id: Option<String>,
    side_chat: bool,
    delegated: bool,
    settled_at: Option<i64>,
    pinned: bool,
    snoozed: bool,
    may_be_live: bool,
    has_remote_tasks: bool,
}

impl IndexRow {
    fn is_older_settled(&self, before: i64) -> bool {
        !self.is_subagent
            && !self.side_chat
            && !self.delegated
            && self.settled_at.is_some_and(|at| at < before)
    }
}

/// The expressions migration 98 indexes; SQLite takes them from the index only when they match.
fn indexed(path: &str) -> String {
    format!("CASE WHEN json_valid(t.payload_json) THEN json_extract(t.payload_json, '{path}') END")
}

/// `listActiveShellIndex`. `may_be_live` is a superset of [`is_live`].
fn read_index(connection: &Connection) -> rusqlite::Result<Vec<IndexRow>> {
    let sql = format!(
        "SELECT t.thread_id, t.project_id, {relationship}, {parent}, {root}, {side_chat},
          {environment} IS NOT NULL AND {source} IS NOT NULL,
          {settled_override}, {settled_at}, {pinned_at} IS NOT NULL, {snoozed} IS NOT NULL,
          (t.thread_id IN (
            SELECT r.thread_id FROM orchestration_v2_projection_runs r
            WHERE r.status IN ('queued', 'preparing', 'starting', 'running', 'waiting'))
          OR t.thread_id IN (
            SELECT r.thread_id FROM orchestration_v2_projection_runs r
            WHERE CASE WHEN json_valid(r.payload_json)
              THEN json_type(r.payload_json, '$.delegatedCompletion.delivery') = 'object'
              ELSE 0 END)
          OR t.thread_id IN (
            SELECT request.thread_id FROM orchestration_v2_projection_runtime_requests request
            WHERE request.status = 'pending')
          OR t.thread_id IN (
            SELECT item.thread_id FROM orchestration_v2_projection_turn_items item
              INDEXED BY orchestration_v2_projection_turn_items_shell_pending_idx
            WHERE item.type IN ('command_execution', 'dynamic_tool', 'subagent')
              AND item.status NOT IN ('completed', 'interrupted', 'failed', 'cancelled'))
          OR t.thread_id IN (
            SELECT link_request.thread_id FROM orchestration_v2_projection_turn_items link_request
            WHERE link_request.type = 'link_request' AND link_request.status = 'waiting')
          OR t.thread_id IN (
            SELECT n.thread_id FROM orchestration_v2_projection_nodes n
              INDEXED BY orchestration_v2_projection_nodes_live_idx
            WHERE n.status IN ('pending', 'starting', 'running', 'waiting')
              AND n.kind = 'root_turn' AND n.run_id IS NULL)
          OR t.thread_id IN (
            SELECT provider_thread.thread_id
            FROM orchestration_v2_projection_provider_threads provider_thread
            WHERE CASE WHEN json_valid(provider_thread.payload_json)
              THEN json_array_length(provider_thread.payload_json, '$.pendingBackgroundTasks') > 0
              ELSE 0 END)
          OR CASE WHEN {first_pull_request} IS NOT NULL
            THEN EXISTS (SELECT 1 FROM json_each(t.payload_json, '$.pullRequests') link
              WHERE json_type(link.value, '$.watch') IS NOT NULL)
            ELSE 0 END),
          t.thread_id IN (
            SELECT subagent.thread_id FROM orchestration_v2_projection_subagents subagent
            WHERE subagent.origin = 'app_owned' AND subagent.child_thread_id IS NULL
              AND json_type(subagent.payload_json, '$.remoteChild') = 'object')
        FROM orchestration_v2_projection_threads t
        WHERE t.deleted_at IS NULL AND t.archived_at IS NULL
        ORDER BY t.updated_at ASC, t.thread_id ASC",
        relationship = indexed("$.lineage.relationshipToParent"),
        parent = indexed("$.lineage.parentThreadId"),
        root = indexed("$.lineage.rootThreadId"),
        side_chat = indexed("$.lineage.sideChat"),
        environment = indexed("$.delegatedFrom.environmentId"),
        source = indexed("$.delegatedFrom.threadId"),
        settled_override = indexed("$.settledOverride"),
        settled_at = indexed("$.settledAt"),
        pinned_at = indexed("$.pinnedAt"),
        snoozed = indexed("$.snoozedUntil"),
        first_pull_request = indexed("$.pullRequests[0]").replace("json_extract", "json_type"),
    );
    let mut statement = connection.prepare_cached(&sql)?;
    let rows = statement.query_map([], |row| {
        let settled = row.get::<_, Option<String>>(7)?.as_deref() == Some("settled");
        let settled_at: Option<String> = row.get(8)?;
        Ok(IndexRow {
            id: row.get(0)?,
            project_id: row.get(1)?,
            is_subagent: row.get::<_, Option<String>>(2)?.as_deref() == Some("subagent"),
            parent_id: row.get::<_, Option<String>>(3)?.filter(|id| !id.is_empty()),
            root_id: row.get(4)?,
            side_chat: row.get::<_, Option<i64>>(5)? == Some(1),
            delegated: row.get(6)?,
            settled_at: settled_at
                .filter(|_| settled)
                .as_deref()
                .and_then(crate::time::parse_iso),
            pinned: row.get(9)?,
            snoozed: row.get(10)?,
            may_be_live: row.get::<_, Option<bool>>(11)?.unwrap_or_default(),
            has_remote_tasks: row.get::<_, Option<bool>>(12)?.unwrap_or_default(),
        })
    })?;
    rows.collect()
}

/// `ShellTrimFacts`: what the trims need from every active row, sent or not.
struct Facts {
    remote_task_parents: HashSet<String>,
    /// Above every subagent with children of its own; those threads stay listed.
    nested_ancestors: HashSet<String>,
    /// Unset when no thread is settled, so none is older.
    before: Option<i64>,
    counts: Vec<(String, i64)>,
}

fn facts(rows: &[IndexRow]) -> Facts {
    let subagent_parents: HashSet<&str> = rows
        .iter()
        .filter(|row| row.is_subagent)
        .filter_map(|row| row.parent_id.as_deref())
        .collect();
    let mut settled: Vec<i64> = rows
        .iter()
        .filter(|row| !row.is_subagent && !row.side_chat)
        .filter_map(|row| row.settled_at)
        .collect();
    settled.sort_unstable_by(|left, right| right.cmp(left));
    let before = settled
        .get(NEWEST_SETTLED_KEPT - 1)
        .or(settled.last())
        .copied();
    let mut counts: Vec<(String, i64)> = Vec::new();
    let mut nested_ancestors = HashSet::new();
    for row in rows {
        if before.is_some_and(|before| row.is_older_settled(before)) {
            match counts.iter_mut().find(|(id, _)| *id == row.project_id) {
                Some((_, count)) => *count += 1,
                None => counts.push((row.project_id.clone(), 1)),
            }
        }
        if row.is_subagent && subagent_parents.contains(row.id.as_str()) {
            nested_ancestors.extend(row.parent_id.iter().chain(&row.root_id).cloned());
        }
    }
    Facts {
        remote_task_parents: rows
            .iter()
            .filter(|row| row.has_remote_tasks)
            .map(|row| row.id.clone())
            .collect(),
        nested_ancestors,
        before,
        counts,
    }
}

/// `subagentChainIds`: the kept subagents and every subagent above them. Each row is its id, its
/// parent when it is a subagent, and whether to keep it.
fn subagent_chains<'a>(
    rows: impl Iterator<Item = (&'a str, bool, Option<&'a str>, bool)>,
) -> HashSet<String> {
    let rows: Vec<_> = rows.collect();
    let by_id: HashMap<&str, (bool, Option<&str>)> = rows
        .iter()
        .map(|(id, subagent, parent, _)| (*id, (*subagent, *parent)))
        .collect();
    let mut kept = HashSet::new();
    for (id, _, _, _) in rows.iter().filter(|row| row.1 && row.3) {
        let mut current = Some(*id);
        while let Some(id) = current {
            let Some((true, parent)) = by_id.get(id) else {
                break;
            };
            if !kept.insert(id.to_owned()) {
                break;
            }
            current = *parent;
        }
    }
    kept
}

/// `shellSubscriberThreadIds`: a superset of the threads the trims keep.
fn candidate_ids(rows: &[IndexRow], facts: &Facts, trims: Trims) -> Vec<String> {
    let kept = subagent_chains(rows.iter().map(|row| {
        (
            row.id.as_str(),
            row.is_subagent,
            row.parent_id.as_deref(),
            !trims.idle_subagents || row.may_be_live || row.has_remote_tasks,
        )
    }));
    let ancestors: HashSet<&String> = rows
        .iter()
        .filter(|row| kept.contains(&row.id) || row.side_chat)
        .flat_map(|row| row.parent_id.iter().chain(&row.root_id))
        .collect();
    rows.iter()
        .filter(|row| {
            if row.is_subagent {
                return kept.contains(&row.id);
            }
            !trims.older_settled
                || !facts
                    .before
                    .is_some_and(|before| row.is_older_settled(before))
                || row.pinned
                || row.snoozed
                || row.may_be_live
                || row.has_remote_tasks
                || ancestors.contains(&row.id)
                || facts.nested_ancestors.contains(&row.id)
        })
        .map(|row| row.id.clone())
        .collect()
}

fn lineage<'a>(shell: &'a Value, key: &str) -> Option<&'a str> {
    str_field(&shell["lineage"], key)
}

fn is_subagent(shell: &Value) -> bool {
    lineage(shell, "relationshipToParent") == Some("subagent")
}

/// `isListedThreadLineage`.
fn is_listed(shell: &Value) -> bool {
    !is_subagent(shell)
        && shell["lineage"]["sideChat"] != true
        && shell["lineage"]["workflowStep"] != true
}

/// `isLiveSubagentShell`: a child that can still need the user or hold its parent.
fn is_live(shell: &Value) -> bool {
    !shell["activityRunStatus"].is_null()
        || matches!(
            str_field(shell, "status"),
            Some("queued" | "preparing" | "starting" | "running" | "waiting")
        )
        || !shell["pendingRuntimeRequest"].is_null()
        || shell["pendingBackgroundTasks"]
            .as_array()
            .is_some_and(|tasks| !tasks.is_empty())
}

/// `isOlderSettledThreadShell`.
fn is_older_settled(shell: &Value, before: i64) -> bool {
    is_listed(shell)
        && shell["delegatedFrom"].is_null()
        && str_field(shell, "settledOverride") == Some("settled")
        && date_ms(shell, "settledAt").is_some_and(|at| at < before)
}

/// `trimShellSnapshot`.
fn trim(snapshot: &mut Value, facts: &Facts, trims: Trims, now: i64) {
    let Some(threads) = snapshot["threads"].as_array_mut() else {
        return;
    };
    let id = |shell: &Value| str_field(shell, "id").unwrap_or_default().to_owned();
    if trims.idle_subagents {
        let kept = subagent_chains(threads.iter().map(|shell| {
            let id = str_field(shell, "id").unwrap_or_default();
            (
                id,
                is_subagent(shell),
                lineage(shell, "parentThreadId"),
                is_live(shell) || facts.remote_task_parents.contains(id),
            )
        }));
        threads.retain(|shell| !is_subagent(shell) || kept.contains(&id(shell)));
    }
    if !trims.older_settled {
        return;
    }
    let before = facts.before.unwrap_or(now);
    let ancestors: HashSet<String> = threads
        .iter()
        .filter(|shell| !is_listed(shell))
        .flat_map(|shell| {
            [
                lineage(shell, "parentThreadId"),
                lineage(shell, "rootThreadId"),
            ]
        })
        .flatten()
        .map(str::to_owned)
        .collect();
    threads.retain(|shell| {
        let id = id(shell);
        !is_older_settled(shell, before)
            || !shell["pinnedAt"].is_null()
            || date_ms(shell, "snoozedUntil").is_some_and(|until| until > now)
            || is_live(shell)
            || ancestors.contains(&id)
            || facts.nested_ancestors.contains(&id)
            || facts.remote_task_parents.contains(&id)
    });
    let counts: Vec<Value> = facts
        .counts
        .iter()
        .map(|(project_id, count)| json!({"projectId": project_id, "count": count}))
        .collect();
    snapshot["olderSettled"] = json!({
        "before": crate::time::format_iso(before),
        "asOfSequence": snapshot["snapshotSequence"],
        "counts": counts,
    });
}

/// `loadSubscriberShellSnapshot`.
pub fn read_subscriber_snapshot(connection: &Connection, trims: Trims) -> rusqlite::Result<Value> {
    if !trims.any() {
        return read_shell_snapshot(connection, None);
    }
    let index = read_index(connection)?;
    let facts = facts(&index);
    let ids = candidate_ids(&index, &facts, trims);
    let mut snapshot = read_shell_snapshot(connection, Some(&ids))?;
    trim(&mut snapshot, &facts, trims, crate::time::now_ms());
    Ok(snapshot)
}

/// `getThreadFamily`: the active threads that share the thread's root.
pub fn read_thread_family(connection: &Connection, thread_id: &str) -> rusqlite::Result<Value> {
    let mut statement = connection.prepare_cached(
        "SELECT t.thread_id FROM orchestration_v2_projection_threads t
         WHERE t.deleted_at IS NULL AND t.archived_at IS NULL
           AND CASE WHEN json_valid(t.payload_json)
             THEN json_extract(t.payload_json, '$.lineage.rootThreadId') END = (
             SELECT json_extract(member.payload_json, '$.lineage.rootThreadId')
             FROM orchestration_v2_projection_threads member WHERE member.thread_id = ?1)",
    )?;
    let ids: Vec<String> = statement
        .query_map([thread_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(json!({
        "snapshotSequence": latest_application_sequence(connection)?,
        "threads": read_active_thread_shells(connection, &ids)?,
    }))
}

/// `OrchestrationV2GetOlderSettledThreadsInput`.
pub struct OlderSettled {
    settled_at: String,
    thread_id: Option<String>,
    project_ids: Option<Vec<String>>,
    limit: i64,
}

impl OlderSettled {
    pub fn decode(payload: &Value) -> Option<Self> {
        let optional = |value: &Value| match value {
            Value::Null => Some(None),
            Value::String(text) => {
                let text = text.trim();
                (!text.is_empty()).then(|| Some(text.to_owned()))
            }
            _ => None,
        };
        let project_ids = match &payload["projectIds"] {
            Value::Null => None,
            ids => Some(
                ids.as_array()?
                    .iter()
                    .map(|id| optional(id).flatten())
                    .collect::<Option<Vec<_>>>()?,
            ),
        };
        Some(Self {
            settled_at: payload["before"]["settledAt"].as_str()?.to_owned(),
            thread_id: optional(&payload["before"]["threadId"])?,
            project_ids,
            limit: payload["limit"]
                .as_i64()
                .filter(|limit| (0..=50).contains(limit))?,
        })
    }
}

/// `loadOlderSettledThreadsPage`: one page below the cursor, newest settle first; a limit of 0
/// counts them per project instead.
pub fn read_older_settled(
    connection: &Connection,
    request: &OlderSettled,
) -> rusqlite::Result<Value> {
    const OLDER: &str = "WITH older AS (
        SELECT t.thread_id, t.project_id, json_extract(t.payload_json, '$.settledAt') AS settled_at
        FROM orchestration_v2_projection_threads t
        WHERE t.deleted_at IS NULL AND t.archived_at IS NULL
          AND json_extract(t.payload_json, '$.lineage.relationshipToParent') IS NOT 'subagent'
          AND json_extract(t.payload_json, '$.lineage.sideChat') IS NOT 1
          AND json_type(t.payload_json, '$.delegatedFrom') IS NOT 'object'
          AND json_extract(t.payload_json, '$.settledOverride') = 'settled'
          AND json_extract(t.payload_json, '$.settledAt') IS NOT NULL
          AND (?3 IS NULL OR t.project_id IN (SELECT value FROM json_each(?3))))";
    const BELOW: &str = "(older.settled_at < ?1
        OR (?2 IS NOT NULL AND older.settled_at = ?1 AND older.thread_id > ?2))";
    let projects = request
        .project_ids
        .as_ref()
        .map(|ids| json!(ids).to_string());
    let mut page = Map::new();
    page.insert(
        "snapshotSequence".into(),
        json!(latest_application_sequence(connection)?),
    );
    if request.limit == 0 {
        let mut statement = connection.prepare_cached(&format!(
            "{OLDER} SELECT older.project_id, COUNT(*) FROM older WHERE {BELOW}
             GROUP BY older.project_id"
        ))?;
        let counts: Vec<Value> = statement
            .query_map(params![request.settled_at, request.thread_id, projects], |row| {
                Ok(json!({"projectId": row.get::<_, String>(0)?, "count": row.get::<_, i64>(1)?}))
            })?
            .collect::<rusqlite::Result<_>>()?;
        page.insert("threads".into(), json!([]));
        page.insert("counts".into(), json!(counts));
        return Ok(Value::Object(page));
    }
    let mut statement = connection.prepare_cached(&format!(
        "{OLDER} SELECT older.thread_id FROM older WHERE {BELOW}
         ORDER BY older.settled_at DESC, older.thread_id ASC LIMIT ?4"
    ))?;
    let ids: Vec<String> = statement
        .query_map(
            params![
                request.settled_at,
                request.thread_id,
                projects,
                request.limit
            ],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let mut threads = read_active_thread_shells(connection, &ids)?;
    threads.sort_by_key(|thread| ids.iter().position(|id| thread["id"] == *id.as_str()));
    page.insert("threads".into(), json!(threads));
    page.insert("counts".into(), json!([]));
    Ok(Value::Object(page))
}

/// `guardShellChains`: a live child's row goes out only once the client holds the rows between it
/// and its listed ancestor, else a fresh snapshot replaces it.
#[derive(Default)]
pub struct Chains {
    /// Rows the client holds, each with where a walk up from it goes next.
    held: HashMap<String, Option<String>>,
    /// Ancestors the last snapshot itself lacked: archived or deleted, so another lacks them too.
    absent: HashSet<String>,
    /// Whether `held` is every row the client holds. A resumed client's is not: it holds rows from
    /// before, its roots among them.
    complete: bool,
}

impl Chains {
    pub fn of(snapshot: &Value) -> Self {
        let threads = snapshot["threads"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let mut chains = Self::default();
        for thread in threads {
            chains.hold(thread);
        }
        chains.absent = threads
            .iter()
            .filter_map(|thread| chains.missing_ancestor(thread))
            .collect();
        chains.complete = true;
        chains
    }

    pub fn hold(&mut self, thread: &Value) {
        if let Some(id) = str_field(thread, "id") {
            self.held.insert(id.to_owned(), next_in_walk(thread));
        }
    }

    pub fn remove(&mut self, thread_id: &str) {
        self.held.remove(thread_id);
    }

    pub fn needs_snapshot(&self, thread: &Value) -> bool {
        self.missing_ancestor(thread).is_some_and(|id| {
            !self.absent.contains(&id)
                && (self.complete || lineage(thread, "rootThreadId") != Some(&id))
        })
    }

    fn missing_ancestor(&self, thread: &Value) -> Option<String> {
        if is_listed(thread) || !is_live(thread) {
            return None;
        }
        let mut seen = HashSet::new();
        let mut next = next_in_walk(thread);
        while let Some(id) = next {
            if !seen.insert(id.clone()) {
                return None;
            }
            match self.held.get(&id) {
                None => return Some(id),
                Some(above) => next = above.clone(),
            }
        }
        None
    }
}

fn next_in_walk(thread: &Value) -> Option<String> {
    if is_listed(thread) {
        return None;
    }
    lineage(thread, "parentThreadId").map(str::to_owned)
}
