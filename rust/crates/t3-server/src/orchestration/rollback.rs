//! `CheckpointRollbackService.execute` for an accepted `checkpoint.rollback`: the provider
//! conversation moves back to the checkpoint, the thread's folder and its repositories are restored
//! to their snapshots when asked, and the later runs are marked rolled back.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use super::sink::{Event, read_payload};
use super::{parse_payload, str_field};
use crate::time::now_iso;

/// What `getCheckpointRollbackContext` reads, already validated for a conversation rewind.
pub struct Prepared {
    pub thread_id: String,
    pub provider_thread: Value,
    pub cwd: String,
    pub target_ordinal: i64,
    /// The provider turn the conversation is kept up to; none rewinds to the thread start.
    pub target_turn: Option<Value>,
    /// The kept run was a `/compact` command.
    pub target_compacted: bool,
    /// The provider thread's turns still in its conversation (rolled-back attempts left out).
    pub provider_thread_turns: Vec<Value>,
    pub runs_to_rollback: Vec<Value>,
    root_nodes: Vec<Value>,
    stale_checkpoints: Vec<Value>,
    discarded_plans: Vec<Value>,
    discarded_handoffs: Vec<Value>,
    /// The handoff that opened this provider thread, cleared by a rewind to its start.
    rewind_handoff: Option<Value>,
    intermediate_baseline: bool,
    /// The provider never started a native conversation, so there is nothing to rewind.
    provider_never_started: bool,
    /// Whether the thread's files go back too, not only its conversation.
    pub restore_files: bool,
    /// The snapshot of the thread's own folder a file rewind restores; none for a task folder whose
    /// project folder is a folder of links.
    pub restore: Option<super::checkpoints::RestoreTarget>,
    /// The rewound scope, whose later checkpoints' refs are deleted after the rewind commits.
    pub scope: super::checkpoints::Scope,
    pub root_scope: Value,
    pub reach: super::checkpoints::Reach,
    pub branch: Option<String>,
    /// Started through a link below full access, which never runs a project's own commands.
    pub fenced: bool,
    pub in_task_folder: bool,
    /// The checkpoints recorded for the thread's repositories.
    repository_checkpoints: Vec<Value>,
    /// Labels of repositories a discarded run changed that have no snapshot to go back to.
    unrestored: Vec<String>,
}

/// `repositoryRewindCheckpoint`: the checkpoint a file rewind to run `target` restores a repository
/// to. Its records are sparse: the first snapshot at or after the target is the target's own, or
/// the baseline taken before the first later run that changed the repository.
pub fn repository_rewind_checkpoint<'a>(
    checkpoints: &'a [Value],
    scope_id: &str,
    target: i64,
) -> Option<&'a Value> {
    let ordinal = |checkpoint: &Value| {
        checkpoint["ordinalWithinScope"]
            .as_i64()
            .unwrap_or_default()
    };
    let own = || {
        checkpoints
            .iter()
            .filter(|checkpoint| str_field(checkpoint, "scopeId") == Some(scope_id))
    };
    let first = own()
        .filter(|checkpoint| checkpoint["status"] == "ready" && ordinal(checkpoint) >= target)
        .min_by_key(|checkpoint| ordinal(checkpoint))?;
    // A later run's own checkpoint holds that run's changes, not the state before them.
    if ordinal(first) != target && !first["runId"].is_null() {
        return None;
    }
    // A run whose snapshot failed in between may have changed the repository unrecorded.
    let unrecorded = own().any(|checkpoint| {
        !checkpoint["runId"].is_null()
            && (checkpoint["status"] == "error" || checkpoint["status"] == "missing")
            && ordinal(checkpoint) > target
            && ordinal(checkpoint) < ordinal(first)
    });
    (!unrecorded).then_some(first)
}

/// A thread's checkpoints of tracked repositories.
pub fn repository_checkpoints(
    connection: &Connection,
    thread_id: &str,
) -> rusqlite::Result<Vec<Value>> {
    payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_checkpoints
         WHERE thread_id = ?1 AND scope_id IN (
           SELECT scope_id FROM orchestration_v2_projection_checkpoint_scopes
           WHERE thread_id = ?1 AND json_extract(payload_json, '$.repositoryPath') IS NOT NULL)
         ORDER BY scope_id ASC, ordinal_within_scope ASC",
        [thread_id],
    )
}

impl Prepared {
    /// Which of the thread's repositories go back, given their scopes; the ones a discarded run
    /// changed without a snapshot of how they were stay as they are and are reported.
    pub fn restore_repositories(
        &mut self,
        scopes: &[Value],
    ) -> Vec<super::checkpoints::RestoreTarget> {
        let mut targets = Vec::new();
        for scope in scopes {
            let record = super::checkpoints::Scope::from_payload(scope);
            if let Some(checkpoint) = repository_rewind_checkpoint(
                &self.repository_checkpoints,
                &record.id,
                self.target_ordinal,
            ) {
                targets.push(restore_target(record, checkpoint));
            } else if self.repository_checkpoints.iter().any(|checkpoint| {
                str_field(checkpoint, "scopeId") == Some(&record.id)
                    && checkpoint["ordinalWithinScope"].as_i64() > Some(self.target_ordinal)
                    && (checkpoint["status"] == "ready" || !checkpoint["runId"].is_null())
            }) {
                eprintln!(
                    "Edit from here cannot restore a repository without a snapshot (thread {}): {}",
                    self.thread_id, record.cwd
                );
                self.unrestored.push(str_field(scope, "label").map_or_else(
                    || crate::workspace::paths::basename(&record.cwd),
                    str::to_owned,
                ));
            }
        }
        targets
    }

    /// The runs the rewind discards, by ordinal.
    pub fn discarded_ordinals(&self) -> Vec<i64> {
        self.runs_to_rollback
            .iter()
            .filter_map(|run| run["ordinal"].as_i64())
            .collect()
    }

    /// The refs of the rewound scope's discarded checkpoints.
    pub fn stale_refs(&self) -> Vec<String> {
        self.stale_checkpoints
            .iter()
            .filter(|checkpoint| str_field(checkpoint, "scopeId") == Some(self.scope.id.as_str()))
            .filter_map(|checkpoint| str_field(checkpoint, "ref").map(str::to_owned))
            .collect()
    }
}

fn restore_target(
    scope: super::checkpoints::Scope,
    checkpoint: &Value,
) -> super::checkpoints::RestoreTarget {
    super::checkpoints::RestoreTarget {
        scope,
        checkpoint_ref: str_field(checkpoint, "ref").unwrap_or_default().to_owned(),
        status: str_field(checkpoint, "status")
            .unwrap_or_default()
            .to_owned(),
        ordinal: checkpoint["ordinalWithinScope"]
            .as_i64()
            .unwrap_or_default(),
    }
}

/// `isIntermediateCheckpointBaseline`: a baseline taken between runs, with no run of its own.
pub fn is_intermediate_baseline(checkpoint: &Value) -> bool {
    checkpoint["appRunOrdinal"].is_null()
        && checkpoint["runId"].is_null()
        && checkpoint["ordinalWithinScope"]
            .as_i64()
            .unwrap_or_default()
            > 0
}

/// The `rewindHandoff` of `getCheckpointRollbackContext`: the full-thread summary that started
/// this provider thread after the run before it failed on another provider
/// (`findProviderHandoffAtRewindBoundary`).
pub fn rewind_handoff(
    connection: &Connection,
    thread_id: &str,
    provider_thread: &Value,
    checkpoint: &Value,
    scope: &Value,
) -> rusqlite::Result<Option<Value>> {
    if str_field(scope, "kind") != Some("root_run") || !is_intermediate_baseline(checkpoint) {
        return Ok(None);
    }
    let target_ordinal = checkpoint["appRunOrdinal"]
        .as_i64()
        .or_else(|| checkpoint["ordinalWithinScope"].as_i64())
        .unwrap_or_default();
    let row: Option<(String, String)> = connection
        .query_row(
            "SELECT source.payload_json, handoff.payload_json
             FROM orchestration_v2_projection_runs AS source
             JOIN orchestration_v2_projection_runs AS destination
               ON destination.thread_id = source.thread_id AND destination.ordinal = source.ordinal + 1
             JOIN orchestration_v2_projection_context_handoffs AS handoff
               ON handoff.context_handoff_id = json_extract(destination.payload_json, '$.contextHandoffId')
             WHERE source.thread_id = ?1 AND source.ordinal = ?2
               AND source.status = 'failed' AND handoff.thread_id = source.thread_id
               AND json_extract(destination.payload_json, '$.rootNodeId') = ?3",
            rusqlite::params![thread_id, target_ordinal, str_field(checkpoint, "nodeId")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((source, handoff)) = row else {
        return Ok(None);
    };
    let (Ok(predecessor), Ok(handoff)) = (parse_payload(&source), parse_payload(&handoff)) else {
        return Ok(None);
    };
    let provider_thread_id = str_field(provider_thread, "id");
    let source_id = str_field(&predecessor, "providerThreadId");
    if str_field(&predecessor, "status") != Some("failed")
        || !predecessor["checkpointId"].is_null()
        || source_id.is_none()
        || source_id == provider_thread_id
        || provider_thread["firstRunOrdinal"].as_i64()
            != predecessor["ordinal"].as_i64().map(|o| o + 1)
    {
        return Ok(None);
    }
    let matches = str_field(&handoff, "toProviderThreadId") == provider_thread_id
        && handoff["fromProviderThreadIds"]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id.as_str() == source_id))
        && handoff["coveredRunOrdinals"]["to"] == predecessor["ordinal"]
        && str_field(&handoff, "strategy") == Some("full_thread_summary")
        && str_field(&handoff, "status") == Some("ready");
    Ok(matches.then_some(handoff))
}

/// `isCheckpointRestoreIsolated`: a file restore resets the whole checkout, so it needs a worktree
/// no other thread, side chat or live provider session works in. A file restore in a task folder
/// reaches its repository worktrees too.
pub fn is_restore_isolated(
    connection: &Connection,
    thread: &Value,
    scope_cwd: &str,
    task_folder: Option<&Value>,
) -> rusqlite::Result<bool> {
    use std::path::{Path, PathBuf};
    let Some(worktree_path) = str_field(thread, "worktreePath") else {
        return Ok(false);
    };
    // Storage cleanup may have removed the worktree; its nearest existing ancestor resolves.
    let resolve = |target: &str| -> PathBuf {
        let mut cursor = std::path::absolute(target).unwrap_or_else(|_| PathBuf::from(target));
        let mut trailing = Vec::new();
        loop {
            if let Ok(resolved) = std::fs::canonicalize(&cursor) {
                return trailing
                    .iter()
                    .rev()
                    .fold(resolved, |path, name| path.join(name));
            }
            let Some(parent) = cursor.parent().map(Path::to_path_buf) else {
                return trailing
                    .iter()
                    .rev()
                    .fold(cursor, |path, name| path.join(name));
            };
            if let Some(name) = cursor.file_name() {
                trailing.push(name.to_owned());
            }
            cursor = parent;
        }
    };
    let cwd = resolve(scope_cwd);
    if cwd != resolve(worktree_path) {
        return Ok(false);
    }
    let restored: Vec<PathBuf> = std::iter::once(cwd)
        .chain(
            task_folder
                .and_then(|folder| folder["repositories"].as_array())
                .into_iter()
                .flatten()
                .filter_map(|repository| str_field(repository, "worktreePath"))
                .map(resolve),
        )
        .collect();
    let thread_id = str_field(thread, "id").unwrap_or_default();
    let others = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_threads
         WHERE thread_id <> ?1 AND json_extract(payload_json, '$.deletedAt') IS NULL
         ORDER BY thread_id ASC",
        [thread_id],
    )?;
    let mut checked = std::collections::HashSet::new();
    for other in &others {
        let other_id = str_field(other, "id").unwrap_or_default();
        let active: bool = connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id = ?1
               AND status IN ('queued', 'preparing', 'starting', 'running', 'waiting'))",
            [other_id],
            |row| row.get(0),
        )?;
        // An idle side chat that only answered questions never touched the shared worktree.
        if other["lineage"]["sideChat"] == true
            && !active
            && str_field(other, "worktreePath") == Some(worktree_path)
        {
            let tools: bool = connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items
                   WHERE thread_id = ?1
                     AND type IN ('command_execution', 'file_change', 'dynamic_tool'))",
                [other_id],
                |row| row.get(0),
            )?;
            if !tools {
                continue;
            }
        }
        if str_field(other, "worktreePath") == Some(worktree_path)
            && !active
            && is_stopped_subagent(connection, thread_id, other)?
        {
            continue;
        }
        let mut paths: Vec<String> = str_field(other, "worktreePath")
            .map(str::to_owned)
            .into_iter()
            .collect();
        let mut statement = connection.prepare(
            "SELECT json_extract(payload_json, '$.cwd') FROM orchestration_v2_projection_checkpoint_scopes
             WHERE thread_id = ?1 ORDER BY ordinal_within_parent ASC, scope_id ASC",
        )?;
        paths.extend(
            statement
                .query_map([other_id], |row| row.get::<_, Option<String>>(0))?
                .filter_map(Result::ok)
                .flatten(),
        );
        // Errored sessions can still stream, and a session serving one thread keeps its cwd.
        paths.extend(
            payloads(
                connection,
                "SELECT payload_json FROM orchestration_v2_projection_provider_sessions
                 WHERE thread_id = ?1 OR provider_session_id IN (
                   SELECT json_extract(payload_json, '$.providerSessionId')
                   FROM orchestration_v2_projection_provider_threads WHERE thread_id = ?1)",
                [other_id],
            )?
            .iter()
            .filter(|session| {
                str_field(session, "status") != Some("stopped")
                    && session["capabilities"]["sessions"]["supportsMultipleProviderThreadsPerSession"]
                        != true
            })
            .filter_map(|session| str_field(session, "cwd").map(str::to_owned)),
        );
        if str_field(other, "worktreePath").is_none() {
            let root: Option<String> = connection
                .query_row(
                    "SELECT workspace_root FROM projection_projects WHERE project_id = ?1",
                    [str_field(other, "projectId").unwrap_or_default()],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(root) = root else {
                return Ok(false);
            };
            paths.push(root);
        }
        for candidate in paths {
            if !checked.insert(candidate.clone()) {
                continue;
            }
            let other_cwd = resolve(&candidate);
            if restored
                .iter()
                .any(|folder| other_cwd.starts_with(folder) || folder.starts_with(&other_cwd))
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// `STOPPED_SUBAGENT_STATUSES`. Failed stays out: errored sessions can keep streaming into the
/// worktree.
fn is_stopped(status: Option<&str>) -> bool {
    matches!(status, Some("completed" | "interrupted" | "cancelled"))
}

/// Whether `other`, which has no active run, is a subagent of `thread_id` that ended for good: its
/// changes in the shared worktree are the thread's own turn's.
fn is_stopped_subagent(
    connection: &Connection,
    thread_id: &str,
    other: &Value,
) -> rusqlite::Result<bool> {
    let read_thread = |id: &str| {
        read_payload(
            connection,
            "orchestration_v2_projection_threads",
            "thread_id",
            id,
        )
    };
    let other_id = str_field(other, "id").unwrap_or_default();
    let (Some(parent_id), Some(task_id)) = (
        str_field(&other["lineage"], "parentThreadId"),
        str_field(&other["forkedFrom"], "nodeId"),
    ) else {
        return Ok(false);
    };
    if other["forkedFrom"]["type"] != "node" {
        return Ok(false);
    }
    let mut ancestors: Vec<String> = Vec::new();
    let mut current = other.clone();
    loop {
        if current["lineage"]["relationshipToParent"] != "subagent" {
            return Ok(false);
        }
        let Some(parent) = str_field(&current["lineage"], "parentThreadId").map(str::to_owned)
        else {
            return Ok(false);
        };
        if ancestors.contains(&parent) {
            return Ok(false);
        }
        ancestors.push(parent.clone());
        if parent == thread_id {
            break;
        }
        match read_thread(&parent)?.filter(|parent| parent["deletedAt"].is_null()) {
            Some(parent) => current = parent,
            None => return Ok(false),
        }
    }
    let Some(shell) = super::shell::read_thread_shell(connection, other_id)? else {
        return Ok(false);
    };
    let native = other["creationSource"] == "provider";
    let runs: i64 = connection.query_row(
        "SELECT COUNT(*) FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
        [other_id],
        |row| row.get(0),
    )?;
    // Native children can be runless; their completion lives on the parent's task record.
    let ended = is_stopped(str_field(&shell, "status"))
        || (native && shell["status"] == "idle" && runs == 0);
    let live = !shell["activityRunStatus"].is_null()
        || matches!(
            str_field(&shell, "status"),
            Some("preparing" | "queued" | "starting" | "running" | "waiting")
        )
        || !shell["pendingRuntimeRequest"].is_null()
        || shell["pendingBackgroundTasks"]
            .as_array()
            .is_some_and(|tasks| !tasks.is_empty());
    if !ended || live || !shell["activeRunId"].is_null() {
        return Ok(false);
    }
    let task = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_subagents
         WHERE thread_id = ?1 AND subagent_id = ?2",
        [parent_id, task_id],
    )?
    .into_iter()
    .find(|task| str_field(task, "childThreadId") == Some(other_id));
    let origin = if native {
        "provider_native"
    } else {
        "app_owned"
    };
    let Some(task) =
        task.filter(|task| is_stopped(str_field(task, "status")) && task["origin"] == origin)
    else {
        return Ok(false);
    };
    if !native && task["status"] == "completed" {
        return Ok(true);
    }
    // Runless shells omit background work, and a stop can leave tool work unsettled.
    let unsettled: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items
           WHERE thread_id = ?1
             AND type IN ('command_execution', 'file_change', 'dynamic_tool', 'subagent')
             AND json_extract(payload_json, '$.status') IN ('pending', 'running', 'waiting'))",
        [other_id],
        |row| row.get(0),
    )?;
    let provider_threads = |id: &str| {
        payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_provider_threads
             WHERE thread_id = ?1",
            [id],
        )
    };
    let has_background = |provider: &Value| {
        provider["pendingBackgroundTasks"]
            .as_array()
            .is_some_and(|tasks| !tasks.is_empty())
    };
    if unsettled
        || provider_threads(other_id)?
            .iter()
            .any(|provider| provider["status"] == "active" || has_background(provider))
    {
        return Ok(false);
    }
    // Claude can keep a child's unattributed background commands on an ancestor session.
    for ancestor in &ancestors {
        if provider_threads(ancestor)?.iter().any(|provider| {
            provider["providerInstanceId"] == task["providerInstanceId"] && has_background(provider)
        }) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Prepared {
    /// Whether the provider conversation itself has to move (`session.rollbackThread`).
    pub fn rewinds_provider(&self) -> bool {
        !self.runs_to_rollback.is_empty() && !self.provider_never_started
    }
}

/// Why the rollback could not run (`CheckpointRollbackExecutionError.reason`).
#[derive(Debug)]
pub struct Invalid(pub &'static str);

fn payloads(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map(params, |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        if let Ok(value) = parse_payload(&row?) {
            out.push(value);
        }
    }
    Ok(out)
}

fn id_list(values: &[Value], key: &str) -> String {
    json!(
        values
            .iter()
            .filter_map(|value| str_field(value, key))
            .collect::<Vec<_>>()
    )
    .to_string()
}

/// Loads and validates the rollback (`getCheckpointRollbackContext` and the checks `execute` makes
/// before it touches the provider). `None`: the thread is gone and there is nothing to do.
pub fn prepare(
    connection: &Connection,
    thread_id: &str,
    request: &Value,
) -> Result<Option<Prepared>, Invalid> {
    let read =
        |table: &str, key: &str, id: &str| read_payload(connection, table, key, id).ok().flatten();
    let Some(thread) = read(
        "orchestration_v2_projection_threads",
        "thread_id",
        thread_id,
    ) else {
        return Ok(None);
    };
    if thread.get("deletedAt").is_some_and(|d| !d.is_null()) {
        return Ok(None);
    }
    let invalid = Invalid("rollback-target-invalid");
    let provider_thread_id = str_field(request, "providerThreadId").unwrap_or_default();
    let checkpoint_id = str_field(request, "checkpointId").unwrap_or_default();
    let scope_id = str_field(request, "scopeId").unwrap_or_default();
    let provider_thread = read(
        "orchestration_v2_projection_provider_threads",
        "provider_thread_id",
        provider_thread_id,
    );
    let checkpoint = read(
        "orchestration_v2_projection_checkpoints",
        "checkpoint_id",
        checkpoint_id,
    )
    .filter(|c| str_field(c, "threadId") == Some(thread_id));
    let scope = read(
        "orchestration_v2_projection_checkpoint_scopes",
        "scope_id",
        scope_id,
    )
    .filter(|s| str_field(s, "threadId") == Some(thread_id));
    let has_active_run: bool = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_runs
               WHERE thread_id = ?1 AND status IN ('running', 'waiting'))",
            [thread_id],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if has_active_run {
        return Err(invalid);
    }
    let (Some(provider_thread), Some(checkpoint), Some(scope)) =
        (provider_thread, checkpoint, scope)
    else {
        return Err(invalid);
    };
    let restore_files = request["restoreFiles"].as_bool() != Some(false);
    let task_folder = match str_field(&thread, "worktreePath") {
        Some(path) => crate::workspace::projects::find_task_folder(connection, path)
            .map_err(|_| Invalid("unexpected-failure"))?,
        None => None,
    };
    // A linked project folder is not a repository: it has no snapshot, by design.
    let linked_project_folder = task_folder
        .as_ref()
        .is_some_and(|folder| folder["projectIsWorktree"] != true);
    let status = str_field(&checkpoint, "status")
        .unwrap_or_default()
        .to_owned();
    if provider_thread["providerSessionId"].is_null()
        || scope["repositoryPath"].is_string()
        || str_field(&checkpoint, "scopeId") != str_field(&scope, "id")
        || !(status == "ready"
            || (status == "error" && !restore_files)
            || (status == "missing" && (!restore_files || linked_project_folder)))
    {
        return Err(invalid);
    }
    if str_field(&provider_thread, "id") != str_field(&thread, "activeProviderThreadId")
        || str_field(&provider_thread, "providerInstanceId")
            != str_field(&thread["modelSelection"], "instanceId")
    {
        return Err(Invalid("active-provider-changed"));
    }
    let sql_error = |_| Invalid("unexpected-failure");
    let intermediate_baseline = is_intermediate_baseline(&checkpoint);
    let rewind_handoff =
        rewind_handoff(connection, thread_id, &provider_thread, &checkpoint, &scope)
            .map_err(sql_error)?;
    if intermediate_baseline
        && (restore_files
            || rewind_handoff
                .as_ref()
                .is_none_or(|handoff| handoff["delivery"]["status"] != "inline"))
    {
        return Err(Invalid("rollback-target-invalid"));
    }
    let target_ordinal = checkpoint["appRunOrdinal"]
        .as_i64()
        .or_else(|| checkpoint["ordinalWithinScope"].as_i64())
        .unwrap_or_default();
    let scope_record = super::checkpoints::Scope::from_payload(&scope);
    if restore_files
        && !is_restore_isolated(connection, &thread, &scope_record.cwd, task_folder.as_ref())
            .map_err(sql_error)?
    {
        return Err(Invalid("shared-workspace"));
    }
    let restore = (restore_files && status == "ready")
        .then(|| restore_target(scope_record.clone(), &checkpoint));
    let repository_checkpoints = if restore_files && task_folder.is_some() {
        repository_checkpoints(connection, thread_id).map_err(sql_error)?
    } else {
        Vec::new()
    };
    let target_attempt: Option<(String, Option<String>)> = connection
        .query_row(
            "SELECT attempt.attempt_id, attempt.provider_turn_id
             FROM orchestration_v2_projection_run_attempts AS attempt
             JOIN orchestration_v2_projection_runs AS run
               ON attempt.attempt_id = json_extract(run.payload_json, '$.activeAttemptId')
             WHERE run.thread_id = ?1 AND run.ordinal = ?2
               AND run.status != 'rolled_back' AND attempt.thread_id = ?1",
            rusqlite::params![thread_id, target_ordinal],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let runs_to_rollback = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_runs
         WHERE thread_id = ?1 AND ordinal > ?2
           AND status IN ('completed', 'interrupted', 'failed', 'cancelled')
         ORDER BY ordinal ASC",
        rusqlite::params![thread_id, target_ordinal],
    )
    .map_err(sql_error)?;
    let rolled_back_attempts: Vec<String> = {
        let mut statement = connection
            .prepare(
                "SELECT attempt.attempt_id FROM orchestration_v2_projection_run_attempts AS attempt
                 JOIN orchestration_v2_projection_runs AS run ON run.run_id = attempt.run_id
                 WHERE run.thread_id = ?1 AND run.status = 'rolled_back'
                   AND attempt.thread_id = ?1",
            )
            .map_err(sql_error)?;
        statement
            .query_map([thread_id], |row| row.get(0))
            .map_err(sql_error)?
            .filter_map(Result::ok)
            .collect()
    };
    let stale_checkpoints = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_checkpoints
         WHERE thread_id = ?1 AND status = 'ready'
           AND ((scope_id = ?2 AND app_run_ordinal > ?3)
             OR (ordinal_within_scope > ?3 AND scope_id IN (
               SELECT scope_id FROM orchestration_v2_projection_checkpoint_scopes
               WHERE thread_id = ?1 AND kind = 'manual')))
         ORDER BY scope_id = ?2 DESC, scope_id ASC, ordinal_within_scope ASC",
        rusqlite::params![thread_id, scope_id, target_ordinal],
    )
    .map_err(sql_error)?;
    let rolled_back_runs = id_list(&runs_to_rollback, "id");
    let root_nodes = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_nodes
         WHERE thread_id = ?1 AND node_id IN (SELECT value FROM json_each(?2))
         ORDER BY node_id ASC",
        rusqlite::params![thread_id, id_list(&runs_to_rollback, "rootNodeId")],
    )
    .map_err(sql_error)?;
    let target_turn_id = target_attempt.as_ref().and_then(|(_, turn)| turn.clone());
    let target_attempt_id = target_attempt.as_ref().map(|(id, _)| id.clone());
    let provider_turns = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_provider_turns
         WHERE thread_id = ?1 AND (provider_thread_id = ?2 OR provider_turn_id = ?3
           OR run_attempt_id = ?4)
         ORDER BY provider_thread_id ASC, ordinal ASC",
        rusqlite::params![
            thread_id,
            provider_thread_id,
            target_turn_id,
            target_attempt_id
        ],
    )
    .map_err(sql_error)?;
    let discarded_handoffs = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_context_handoffs
         WHERE thread_id = ?1 AND to_provider_thread_id = ?2
           AND json_extract(payload_json, '$.delivery.status') = 'inline'
           AND (json_extract(payload_json, '$.delivery.runId') IN (SELECT value FROM json_each(?3))
             OR (json_extract(payload_json, '$.delivery.runId') IS NULL
               AND target_run_id IN (SELECT value FROM json_each(?3))))
         ORDER BY rowid ASC",
        rusqlite::params![thread_id, provider_thread_id, rolled_back_runs],
    )
    .map_err(sql_error)?;
    let discarded_plans = payloads(
        connection,
        "SELECT payload_json FROM orchestration_v2_projection_plans
         WHERE thread_id = ?1 AND status <> 'superseded'
           AND run_id IN (SELECT value FROM json_each(?2))
         ORDER BY plan_id ASC",
        rusqlite::params![thread_id, rolled_back_runs],
    )
    .map_err(sql_error)?;
    let mut kept_target_turn = None;
    if target_ordinal != 0 && !intermediate_baseline {
        // `latestProviderTurnForAttempt`, then the attempt's recorded turn.
        let target_turn = target_attempt_id.as_deref().and_then(|attempt| {
            provider_turns
                .iter()
                .filter(|turn| str_field(turn, "runAttemptId") == Some(attempt))
                .max_by_key(|turn| turn["ordinal"].as_i64().unwrap_or_default())
                .or_else(|| {
                    provider_turns
                        .iter()
                        .find(|turn| str_field(turn, "id") == target_turn_id.as_deref())
                })
        });
        if target_turn
            .is_none_or(|turn| str_field(turn, "providerThreadId") != Some(provider_thread_id))
        {
            return Err(Invalid("provider-turn-unavailable"));
        }
        kept_target_turn = target_turn.cloned();
    }
    let provider_thread_turns: Vec<Value> = provider_turns
        .iter()
        .filter(|turn| {
            str_field(turn, "providerThreadId") == Some(provider_thread_id)
                && str_field(turn, "runAttemptId")
                    .is_none_or(|attempt| !rolled_back_attempts.iter().any(|id| id == attempt))
        })
        .cloned()
        .collect();
    let kept_turns = provider_turns.iter().any(|turn| {
        str_field(turn, "providerThreadId") == Some(provider_thread_id)
            && str_field(turn, "runAttemptId")
                .is_none_or(|attempt| !rolled_back_attempts.iter().any(|id| id == attempt))
    });
    let target_compacted = kept_target_turn.is_some()
        && payloads(
            connection,
            "SELECT payload_json FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 AND ordinal = ?2 AND status != 'rolled_back'",
            rusqlite::params![thread_id, target_ordinal],
        )
        .map_err(sql_error)?
        .first()
        .is_some_and(|run| crate::provider::is_compaction_run(connection, run).unwrap_or_default());
    let provider_never_started =
        provider_thread["nativeThreadRef"]["nativeId"].is_null() && !kept_turns;
    let root_dir = super::commands::project_root(
        connection,
        str_field(&thread, "projectId").unwrap_or_default(),
    )
    .map_err(|_| Invalid("unexpected-failure"))?;
    let cwd = str_field(&thread, "worktreePath").map_or(root_dir, str::to_owned);
    Ok(Some(Prepared {
        thread_id: thread_id.to_owned(),
        provider_thread,
        cwd,
        target_ordinal,
        target_turn: kept_target_turn,
        target_compacted,
        provider_thread_turns,
        runs_to_rollback,
        root_nodes,
        stale_checkpoints,
        discarded_plans,
        discarded_handoffs,
        rewind_handoff,
        intermediate_baseline,
        provider_never_started,
        restore_files,
        restore,
        scope: scope_record,
        root_scope: scope,
        reach: super::checkpoints::Reach::of(&thread),
        branch: str_field(&thread, "branch").map(str::to_owned),
        fenced: crate::mcp::tools::access::is_fenced(&thread["linkOrigin"]),
        in_task_folder: task_folder.is_some(),
        repository_checkpoints,
        unrestored: Vec::new(),
    }))
}

/// The one write that records the rewind, after the provider moved (`snapshot` is the provider
/// thread it returned, or the unchanged one). `thread` is the thread as it is now and `request_id`
/// the rewind command, which names the repositories left unrestored.
pub fn events(
    prepared: &Prepared,
    snapshot: &Value,
    thread: Option<&Value>,
    request_id: &str,
) -> Vec<Event> {
    let now = now_iso();
    let thread_id = prepared.thread_id.as_str();
    let provider_thread = &prepared.provider_thread;
    let instance = str_field(provider_thread, "providerInstanceId");
    let mut events = Vec::new();
    // First, so a client that sees the runs rolled back already knows what was left.
    if let Some(thread) = thread.filter(|_| !prepared.unrestored.is_empty()) {
        let mut updated = thread.clone();
        updated["rollbackUnrestored"] =
            json!({"requestId": request_id, "repositories": prepared.unrestored});
        updated["updatedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "thread.metadata-updated", &now, updated)
                .instance(str_field(thread, "providerInstanceId")),
        );
    }
    let mut updated = snapshot.clone();
    // Usage measured before the rewind counts discarded turns; the kept turns' reports remain.
    updated["contextUsage"] = Value::Null;
    if prepared.intermediate_baseline {
        updated["firstRunOrdinal"] = provider_thread["firstRunOrdinal"].clone();
    }
    updated["lastRunOrdinal"] = if prepared.target_ordinal == 0 {
        Value::Null
    } else {
        json!(prepared.target_ordinal)
    };
    updated["updatedAt"] = json!(now);
    events.push(
        Event::new(
            thread_id,
            "provider-thread.updated",
            &now,
            super::commands::canonical_provider_thread(updated),
        )
        .driver(str_field(provider_thread, "driver"))
        .instance(instance),
    );
    let rewind_id = prepared
        .rewind_handoff
        .as_ref()
        .and_then(|h| str_field(h, "id"));
    let handoffs = prepared.rewind_handoff.iter().chain(
        prepared
            .discarded_handoffs
            .iter()
            .filter(|handoff| rewind_id.is_none() || str_field(handoff, "id") != rewind_id),
    );
    for handoff in handoffs {
        // Inline history was part of the discarded prompt, even if the native session kept its id.
        let mut cleared = handoff.clone();
        if let Some(object) = cleared.as_object_mut() {
            object.remove("delivery");
        }
        cleared["toProviderThreadId"] = snapshot["id"].clone();
        cleared["updatedAt"] = json!(now);
        events.push(
            Event::new(thread_id, "context-handoff.updated", &now, cleared).instance(instance),
        );
    }
    for checkpoint in &prepared.stale_checkpoints {
        let mut stale = checkpoint.clone();
        stale["status"] = json!("stale");
        events.push(
            Event::new(thread_id, "checkpoint.captured", &now, stale)
                .run(str_field(checkpoint, "runId"))
                .node(str_field(checkpoint, "nodeId"))
                .instance(instance),
        );
    }
    // Every reader skips superseded plans, so the discarded turn's tasks and plan stop showing.
    for plan in &prepared.discarded_plans {
        let mut superseded = plan.clone();
        superseded["status"] = json!("superseded");
        events.push(
            Event::new(thread_id, "plan.updated", &now, superseded)
                .run(str_field(plan, "runId"))
                .node(str_field(plan, "nodeId"))
                .instance(instance),
        );
    }
    for run in &prepared.runs_to_rollback {
        events.extend(rolled_back(thread_id, run, &prepared.root_nodes, &now));
    }
    events
}

/// A run taken back, and its root node.
fn rolled_back(thread_id: &str, run: &Value, nodes: &[Value], now: &str) -> Vec<Event> {
    let run_id = str_field(run, "id");
    let instance = str_field(run, "providerInstanceId");
    let root = nodes
        .iter()
        .find(|node| str_field(node, "id") == str_field(run, "rootNodeId"));
    let mark = |row: &Value| {
        let mut row = row.clone();
        row["status"] = json!("rolled_back");
        row["completedAt"] = json!(now);
        row
    };
    let mut events = vec![
        Event::new(thread_id, "run.updated", now, mark(run))
            .run(run_id)
            .node(root.and_then(|node| str_field(node, "id")))
            .instance(instance),
    ];
    events.extend(root.map(|root| {
        Event::new(thread_id, "node.updated", now, mark(root))
            .run(run_id)
            .node(str_field(root, "id"))
            .instance(instance)
    }));
    events
}

/// `rollBackRewoundRuns`: the provider itself went back to an earlier turn, so the runs whose
/// turns are no longer on its branch (`retained`) are taken back. `reporting` is the run that
/// tells of it.
pub fn native_rewind(
    connection: &Connection,
    provider_thread: &Value,
    retained: &HashSet<String>,
    reporting: &str,
) -> rusqlite::Result<Vec<Event>> {
    let thread_id = str_field(provider_thread, "appThreadId").unwrap_or_default();
    let rows = |table: &str, order: &str| {
        payloads(
            connection,
            &format!(
                "SELECT payload_json FROM orchestration_v2_projection_{table}
                 WHERE thread_id = ?1 ORDER BY {order}"
            ),
            [thread_id],
        )
    };
    let attempts = rows("run_attempts", "rowid")?;
    let turns = rows("provider_turns", "rowid")?;
    let native_turn = |run: &Value| {
        let attempt = attempts
            .iter()
            .find(|attempt| attempt["id"] == run["activeAttemptId"])?;
        let turn = turns.iter().find(|turn| {
            turn["id"] == attempt["providerTurnId"] || turn["runAttemptId"] == attempt["id"]
        })?;
        let native = &turn["nativeTurnRef"];
        (native["strength"] == "strong")
            .then(|| str_field(native, "nativeId").map(str::to_owned))
            .flatten()
    };
    let settled: Vec<(Value, Option<String>)> = rows("runs", "ordinal")?
        .into_iter()
        .filter(|run| {
            run["providerThreadId"] == provider_thread["id"]
                && run["id"] != reporting
                && matches!(
                    str_field(run, "status"),
                    Some("completed" | "interrupted" | "failed")
                )
        })
        .map(|run| {
            let native = native_turn(&run);
            (run, native)
        })
        .collect();
    let is_kept = |native: &Option<String>| native.as_ref().is_some_and(|id| retained.contains(id));
    let last_kept = settled
        .iter()
        .filter(|(_, native)| is_kept(native))
        .filter_map(|(run, _)| run["ordinal"].as_i64())
        .max()
        .unwrap_or(0);
    let dropped: Vec<&Value> = settled
        .iter()
        .filter(|(run, native)| match native {
            None => run["ordinal"].as_i64() > Some(last_kept),
            Some(_) => !is_kept(native),
        })
        .map(|(run, _)| run)
        .collect();
    if dropped.is_empty() {
        return Ok(Vec::new());
    }
    let now = now_iso();
    let mut events = Vec::new();
    for mut checkpoint in rows("checkpoints", "scope_id, ordinal_within_scope")? {
        let is_dropped = checkpoint["status"] == "ready"
            && dropped.iter().any(|run| run["id"] == checkpoint["runId"]);
        if !is_dropped {
            continue;
        }
        checkpoint["status"] = json!("stale");
        let (run, node) = (checkpoint["runId"].clone(), checkpoint["nodeId"].clone());
        events.push(
            Event::new(thread_id, "checkpoint.captured", &now, checkpoint)
                .run(run.as_str())
                .node(node.as_str())
                .instance(str_field(provider_thread, "providerInstanceId")),
        );
    }
    let nodes = rows("nodes", "rowid")?;
    for run in dropped {
        events.extend(rolled_back(thread_id, run, &nodes, &now));
    }
    Ok(events)
}
