//! `orchestration.subscribeShell` (`ShellStream.ts`): a snapshot, or what changed since the
//! client's cursor, then live rows. Everything a subscriber is sent passes one [`Sender`], which
//! must see it all to know what the client already holds.
//!
//! A subscription is taken before the first read, and anything at or before that read's sequence
//! is skipped, so no commit falls between the two.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio::time::{Instant, sleep_until};

use super::engine::{Engine, Published};
use super::live::Chunks;
use super::shell::{latest_application_sequence, read_project_shells, read_shells_of};
use super::shell_changes::{self, Row, Seen, Touch, thread_touch};
use super::shell_trim::{Chains, Trims, read_subscriber_snapshot};
use super::shell_wire::{Compact, encode_item};
use super::thread_stream::{RESTORED_PAYLOAD, is_known_event};
use super::{PROJECTION_SCHEMA_VERSION, str_field};
use crate::forge::enrichment::{self, Change};

/// Unchanged shells are resent after this, so a skipped delta cannot strand a resume cursor.
const UNCHANGED_THREAD_SHELL_RESEND: Duration = Duration::from_secs(5);

/// Commits within this time of the last batch go out together.
const BATCH_WINDOW: Duration = Duration::from_millis(50);
const BATCH_SIZE: usize = 512;

/// Identities found within this time go out together.
const IDENTITY_BATCH: Duration = Duration::from_millis(25);

/// `SHELL_RESUME_MAX_GAP`, `SHELL_REPLAY_PAYLOAD_BUDGET_BYTES`.
const RESUME_MAX_GAP: i64 = 1_000;
const REPLAY_MAX_BYTES: i64 = 8 * 1024 * 1024;

const MAX_PATCH_FIELDS: usize = 12;
const MAX_TRACKED_THREADS: usize = 2_048;

/// The opt-ins of `orchestration.subscribeShell`.
#[derive(Debug, Clone, Default)]
pub struct Options {
    after: Option<i64>,
    http_fallback: bool,
    known_identities: Option<String>,
    completion_marker: bool,
    trims: Trims,
    compact: Compact,
    deltas: bool,
}

impl Options {
    pub fn decode(payload: &Value) -> Option<Self> {
        let after = match payload.get("afterSequence") {
            None => None,
            Some(after) => Some(after.as_i64().filter(|after| *after >= 0)?),
        };
        let accepts = |key: &str| payload[key] == true;
        Some(Self {
            after,
            http_fallback: accepts("httpSnapshotFallback"),
            known_identities: str_field(payload, "knownProjectIdentities").map(str::to_owned),
            completion_marker: accepts("requestCompletionMarker"),
            trims: Trims {
                idle_subagents: accepts("omitIdleSubagents"),
                older_settled: accepts("omitOlderSettled"),
            },
            compact: Compact::of(payload),
            deltas: accepts("acceptShellDeltas"),
        })
    }
}

/// `planShellResume`: how to catch up from a cursor.
enum Resume {
    Snapshot,
    /// Replay the events through this sequence.
    Events(i64),
    /// Read the rows of what changed through this sequence.
    Changes(i64, Vec<Touch>),
}

fn pruned_through(connection: &Connection) -> rusqlite::Result<i64> {
    Ok(connection
        .query_row(
            "SELECT last_sequence FROM orchestration_v2_projection_metadata
             WHERE projection_name = ?1",
            [super::maintenance::PRUNED_THROUGH],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

fn plan_resume(
    connection: &Connection,
    engine: &Engine,
    after: i64,
    subagents: &mut HashSet<String>,
) -> rusqlite::Result<Resume> {
    let head = latest_application_sequence(connection)?;
    // A cursor at the head missed nothing, even where pruning has passed the head.
    if after == head {
        return Ok(Resume::Events(head));
    }
    if after > head {
        return Ok(Resume::Snapshot);
    }
    if head - after <= RESUME_MAX_GAP && after >= pruned_through(connection)? {
        let bytes: i64 = connection.query_row(
            &format!(
                "SELECT COALESCE(SUM(octet_length({RESTORED_PAYLOAD})), 0)
                 FROM orchestration_events AS event
                   INDEXED BY idx_orchestration_events_application_high_water
                 WHERE event.sequence > ?1 AND event.sequence <= ?2
                   AND (event.aggregate_kind = 'project'
                     OR (event.application_event_version = 2 AND event.aggregate_kind = 'thread'))"
            ),
            params![after, head],
            |row| row.get(0),
        )?;
        if bytes <= REPLAY_MAX_BYTES {
            return Ok(Resume::Events(head));
        }
    }
    let changes = engine
        .changes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .after(after, subagents);
    Ok(match changes {
        // A commit the log never recorded could be pruned before the live rows cover it.
        Some((through, touches)) if through >= head => Resume::Changes(through, touches),
        _ => Resume::Snapshot,
    })
}

/// `loadShellUnlessResumable`: whether the socket can replay from this cursor.
pub fn is_resumable(
    connection: &Connection,
    engine: &Engine,
    after: i64,
) -> rusqlite::Result<bool> {
    let plan = plan_resume(connection, engine, after, &mut HashSet::new())?;
    Ok(!matches!(plan, Resume::Snapshot))
}

fn active_subagents(connection: &Connection) -> rusqlite::Result<HashSet<String>> {
    connection
        .prepare_cached(
            "SELECT thread_id FROM orchestration_v2_projection_threads t
             WHERE deleted_at IS NULL AND archived_at IS NULL
               AND CASE WHEN json_valid(t.payload_json)
                 THEN json_extract(t.payload_json, '$.lineage.relationshipToParent') END = 'subagent'
             ORDER BY updated_at",
        )?
        .query_map([], |row| row.get(0))?
        .collect()
}

/// The touches of the stored events after `after`. Rows a newer build wrote are skipped.
fn replay(
    connection: &Connection,
    after: i64,
    through: i64,
    subagents: &mut HashSet<String>,
) -> rusqlite::Result<Vec<Touch>> {
    let mut statement = connection.prepare_cached(
        "SELECT sequence, aggregate_kind, stream_id, event_type,
           CASE event_type
             WHEN 'turn-item.updated' THEN json_extract(payload_json, '$.type')
             WHEN 'node.updated' THEN json_extract(payload_json, '$.kind')
             WHEN 'thread.created' THEN json_extract(payload_json, '$.lineage.relationshipToParent')
           END,
           event_type = 'node.updated' AND json_extract(payload_json, '$.runId') IS NOT NULL
         FROM orchestration_events
           INDEXED BY idx_orchestration_events_application_high_water
         WHERE sequence > ?1 AND sequence <= ?2
           AND (aggregate_kind = 'project'
             OR (application_event_version = 2 AND aggregate_kind = 'thread'))
         ORDER BY sequence",
    )?;
    let mut rows = statement.query(params![after, through])?;
    let mut touches = Vec::new();
    while let Some(row) = rows.next()? {
        let sequence: i64 = row.get(0)?;
        let is_project = row.get_ref(1)?.as_str()? == "project";
        let id = row.get_ref(2)?.as_str()?;
        let kind = row.get_ref(3)?.as_str()?;
        if is_project {
            if matches!(
                kind,
                "project.created" | "project.meta-updated" | "project.deleted"
            ) {
                touches.push(Touch {
                    row: Row::Project(id.to_owned()),
                    sequence,
                    acknowledges: false,
                });
            }
            continue;
        }
        if !is_known_event(kind) {
            continue;
        }
        let detail = row.get_ref(4)?.as_str_or_null()?;
        let seen = Seen {
            kind,
            detail,
            has_run: row.get(5)?,
            creates_subagent: kind == "thread.created" && detail == Some("subagent"),
        };
        touches.extend(thread_touch(id, sequence, &seen, subagents));
    }
    Ok(touches)
}

/// What the first read of a subscription found.
enum Opening {
    Snapshot(Value),
    /// The client's rows are current through `through` once `replayed` is applied. `None` when it
    /// had missed nothing.
    Resumed {
        through: i64,
        replayed: Option<Vec<Touch>>,
        projects: Vec<Value>,
    },
    SnapshotRequired,
}

fn read_opening(
    connection: &Connection,
    engine: &Engine,
    options: &Options,
) -> rusqlite::Result<(Opening, HashSet<String>)> {
    let snapshot = |connection| {
        Ok((
            Opening::Snapshot(read_subscriber_snapshot(connection, options.trims)?),
            active_subagents(connection)?,
        ))
    };
    let Some(after) = options.after else {
        return snapshot(connection);
    };
    let mut subagents = active_subagents(connection)?;
    let (through, replayed) = match plan_resume(connection, engine, after, &mut subagents)? {
        Resume::Snapshot if options.http_fallback => {
            return Ok((Opening::SnapshotRequired, subagents));
        }
        Resume::Snapshot => return snapshot(connection),
        Resume::Events(through) if through == after => (through, None),
        Resume::Events(through) => {
            let touches = replay(connection, after, through, &mut subagents)?;
            (through, Some(touches))
        }
        Resume::Changes(through, touches) => (through, Some(touches)),
    };
    let opening = Opening::Resumed {
        through,
        replayed,
        projects: read_project_shells(connection)?,
    };
    Ok((opening, subagents))
}

/// `resumeIdentityRoots`: a client that names the current identities holds them already, but it
/// keeps a cached one over an absent one, so a root resolved to none still goes out.
fn resume_roots(projects: &Value, resolved: Vec<String>, known: Option<&str>) -> Vec<String> {
    if known != Some(enrichment::digest(projects).as_str()) {
        return resolved;
    }
    let without: HashSet<&str> = projects
        .as_array()
        .into_iter()
        .flatten()
        .filter(|project| project["repositoryIdentity"].is_null())
        .filter_map(|project| str_field(project, "workspaceRoot"))
        .collect();
    resolved
        .into_iter()
        .filter(|root| without.contains(root.as_str()))
        .collect()
}

/// A shell snapshot that only says which repositories the projects at `roots` are.
fn identity_snapshot(
    sequence: i64,
    projects: &Value,
    older_settled: Option<&Value>,
    mut roots: Vec<String>,
) -> Value {
    let mut seen = HashSet::new();
    roots.retain(|root| seen.insert(root.clone()));
    let projects: Vec<&Value> = projects
        .as_array()
        .into_iter()
        .flatten()
        .filter(|project| str_field(project, "workspaceRoot").is_some_and(|r| seen.contains(r)))
        .collect();
    let mut snapshot = json!({
        "schemaVersion": PROJECTION_SCHEMA_VERSION,
        "snapshotSequence": sequence,
        "threads": [],
        "archivedThreads": [],
        "projects": projects,
    });
    if let Some(older) = older_settled {
        snapshot["olderSettled"] = older.clone();
    }
    json!({"kind": "snapshot", "snapshot": snapshot, "resolvedRepositoryIdentityRoots": roots})
}

/// `shellStreamItemsFromInitialSnapshot`: for roots that name no repository, a marked snapshot
/// that clears an identity the client still holds for them.
fn cleared_identities(snapshot: &Value, mut resolved: Vec<String>) -> Option<Value> {
    resolved.retain(|root| {
        let mut at_root = snapshot["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|project| str_field(project, "workspaceRoot") == Some(root))
            .peekable();
        at_root.peek().is_none() || at_root.any(|p| p["repositoryIdentity"].is_null())
    });
    let sequence = snapshot["snapshotSequence"].as_i64().unwrap_or_default();
    let older = snapshot.get("olderSettled");
    (!resolved.is_empty())
        .then(|| identity_snapshot(sequence, &snapshot["projects"], older, resolved))
}

fn same_but_for_updated_at(left: &Value, right: &Value) -> bool {
    let (Some(left), Some(right)) = (left.as_object(), right.as_object()) else {
        return false;
    };
    left.len() == right.len()
        && left
            .iter()
            .all(|(key, value)| key == "updatedAt" || right.get(key) == Some(value))
}

/// `diffThreadShell`: the fields that changed, or `None` when a whole row must go out.
fn diff(previous: &Value, next: &Value) -> Option<Map<String, Value>> {
    let (previous, next) = (previous.as_object()?, next.as_object()?);
    if previous.keys().any(|key| !next.contains_key(key)) {
        return None;
    }
    let patch: Map<String, Value> = next
        .iter()
        .filter(|(key, value)| *key != "id" && previous.get(*key) != Some(value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (patch.len() <= MAX_PATCH_FIELDS).then_some(patch)
}

/// `skipUnchangedThreadShells`, `dedupeShellEnrichment` and `applyShellStreamWireOptions`.
struct Sender {
    compact: Compact,
    deltas: bool,
    /// The rows the client was last sent and when, least recent first.
    last_sent: IndexMap<String, (Value, Instant)>,
    /// The last snapshot of looked-up identities, which an unchanged one does not repeat.
    enriched: Option<(HashSet<String>, Value)>,
}

impl Sender {
    fn remember(&mut self, id: &str, shell: Value) {
        self.last_sent.shift_remove(id);
        self.last_sent
            .insert(id.to_owned(), (shell, Instant::now()));
        if self.last_sent.len() > MAX_TRACKED_THREADS {
            self.last_sent.shift_remove_index(0);
        }
    }

    fn snapshot(&mut self, item: Value) -> Option<Value> {
        let marked = item["resolvedRepositoryIdentityRoots"].as_array();
        if let Some(roots) = marked {
            let roots = roots
                .iter()
                .filter_map(|root| root.as_str().map(str::to_owned))
                .collect();
            let sent = (roots, item["snapshot"]["projects"].clone());
            if self.enriched.as_ref() == Some(&sent) {
                return None;
            }
            self.enriched = Some(sent);
        } else {
            self.enriched = None;
            self.last_sent.clear();
            if self.deltas {
                for shell in item["snapshot"]["threads"].as_array().into_iter().flatten() {
                    if let Some(id) = str_field(shell, "id") {
                        self.remember(id, shell.clone());
                    }
                }
            }
        }
        Some(encode_item(item, self.compact))
    }

    fn thread(&mut self, touch: &Touch, id: &str, shell: Value) -> Option<Value> {
        let mut patch = None;
        if let Some((previous, sent_at)) = self.last_sent.get(id) {
            if !touch.acknowledges
                && sent_at.elapsed() < UNCHANGED_THREAD_SHELL_RESEND
                && same_but_for_updated_at(previous, &shell)
            {
                return None;
            }
            if self.deltas {
                patch = diff(previous, &shell);
            }
        }
        let item = match patch {
            None => encode_item(
                json!({"kind": "thread.updated", "sequence": touch.sequence,
                    "location": "active", "thread": shell}),
                self.compact,
            ),
            Some(patch) if patch.is_empty() => {
                json!({"kind": "cursor", "sequence": touch.sequence})
            }
            Some(patch) => json!({"kind": "thread.patched", "sequence": touch.sequence,
                "location": "active", "threadId": id, "patch": patch}),
        };
        self.remember(id, shell);
        Some(item)
    }

    fn removed(&mut self, touch: &Touch, id: &str) -> Value {
        self.last_sent.shift_remove(id);
        json!({"kind": "thread.removed", "sequence": touch.sequence, "location": "active",
            "threadId": id})
    }

    fn project(&mut self, touch: &Touch, id: &str, project: Option<Value>) -> Value {
        self.enriched = None;
        match project {
            Some(project) => encode_item(
                json!({"kind": "project.updated", "sequence": touch.sequence, "project": project}),
                self.compact,
            ),
            None => {
                json!({"kind": "project.removed", "sequence": touch.sequence, "projectId": id})
            }
        }
    }
}

struct Stream {
    engine: Arc<Engine>,
    trims: Trims,
    /// The client holds everything through this sequence.
    after: i64,
    subagents: HashSet<String>,
    chains: Chains,
    sender: Sender,
}

pub enum Opened {
    /// The first items, then live ones.
    Live(Vec<Value>, Chunks),
    /// The client must load the snapshot over HTTP; the stream ends with this item.
    SnapshotRequired(Value),
}

pub async fn open(engine: Arc<Engine>, options: Options) -> rusqlite::Result<Opened> {
    let mut published = engine.subscribe();
    let mut identities = enrichment::subscribe();
    let (opening, subagents) = {
        let (reader, options) = (engine.clone(), options.clone());
        engine
            .read(move |connection| read_opening(connection, &reader, &options))
            .await?
    };
    let mut stream = Stream {
        engine,
        trims: options.trims,
        after: options.after.unwrap_or_default(),
        subagents,
        chains: Chains::default(),
        sender: Sender {
            compact: options.compact,
            deltas: options.deltas,
            last_sent: IndexMap::new(),
            enriched: None,
        },
    };
    let mut items = Vec::new();
    let mut marker = json!({"kind": "synchronized"});
    match opening {
        Opening::SnapshotRequired => {
            return Ok(Opened::SnapshotRequired(
                json!({"kind": "snapshot-required"}),
            ));
        }
        Opening::Snapshot(snapshot) => stream.hold_snapshot(snapshot, true, &mut items),
        Opening::Resumed {
            through,
            replayed,
            projects,
        } => {
            let mut projects = Value::Array(projects);
            let resolved = enrichment::enrich(&mut projects);
            let roots = resume_roots(&projects, resolved, options.known_identities.as_deref());
            if !roots.is_empty() {
                let item = identity_snapshot(through, &projects, None, roots);
                items.extend(stream.sender.snapshot(item));
            }
            if let Some(touches) = replayed {
                marker["throughSequence"] = json!(through);
                for batch in touches.chunks(BATCH_SIZE) {
                    stream.rows(batch.to_vec(), &mut items).await?;
                }
            }
            stream.after = stream.after.max(through);
        }
    }
    if options.completion_marker {
        items.push(marker);
    }
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut next = Instant::now();
        loop {
            let items = tokio::select! {
                biased;
                // A subscriber that fell behind ends its stream; the client resubscribes.
                message = async { sleep_until(next).await; published.recv().await } => {
                    let Ok(message) = message else { break };
                    let items = stream.committed(&message, &mut published).await;
                    if items.as_ref().is_some_and(|items| !items.is_empty()) {
                        next = Instant::now() + BATCH_WINDOW;
                    }
                    items
                }
                change = identities.recv() => match change {
                    Ok(change) => stream.identified(change, &mut identities).await,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                () = tx.closed() => break,
            };
            let Some(items) = items else { break };
            if !items.is_empty() && tx.send(items).is_err() {
                break;
            }
        }
    });
    Ok(Opened::Live(items, rx))
}

impl Stream {
    fn hold_snapshot(&mut self, mut snapshot: Value, clears: bool, items: &mut Vec<Value>) {
        let resolved = enrichment::enrich(&mut snapshot["projects"]);
        self.chains = Chains::of(&snapshot);
        self.after = snapshot["snapshotSequence"].as_i64().unwrap_or(self.after);
        let cleared = clears
            .then(|| cleared_identities(&snapshot, resolved))
            .flatten();
        let item = json!({"kind": "snapshot", "snapshot": snapshot});
        items.extend(self.sender.snapshot(item));
        items.extend(cleared.and_then(|item| self.sender.snapshot(item)));
    }

    /// The items of the commits that are waiting; `None` ends the stream.
    async fn committed(
        &mut self,
        first: &Published,
        published: &mut broadcast::Receiver<Arc<Published>>,
    ) -> Option<Vec<Value>> {
        let mut touches = shell_changes::touches(first, self.after, &mut self.subagents);
        while touches.len() < BATCH_SIZE {
            match published.try_recv() {
                Ok(message) => touches.extend(shell_changes::touches(
                    &message,
                    self.after,
                    &mut self.subagents,
                )),
                Err(broadcast::error::TryRecvError::Lagged(_)) => return None,
                Err(_) => break,
            }
        }
        let mut items = Vec::new();
        match self.rows(touches, &mut items).await {
            Ok(()) => Some(items),
            Err(error) => {
                eprintln!("shell stream: {error}");
                None
            }
        }
    }

    /// Reads the touched rows again and adds what the client needs of them.
    async fn rows(&mut self, touches: Vec<Touch>, items: &mut Vec<Value>) -> rusqlite::Result<()> {
        let touches = shell_changes::coalesce(touches);
        if touches.is_empty() {
            return Ok(());
        }
        let threads: Vec<String> = touches
            .iter()
            .filter_map(|touch| match &touch.row {
                Row::Thread(id) => Some(id.clone()),
                Row::Project(_) => None,
            })
            .collect();
        let has_projects = threads.len() < touches.len();
        let (mut shells, mut projects) = self
            .engine
            .read(move |connection| {
                let shells = read_shells_of(connection, &threads)?;
                let projects = if has_projects {
                    read_project_shells(connection)?
                } else {
                    Vec::new()
                };
                Ok((shells, projects))
            })
            .await?;
        for touch in &touches {
            if touch.sequence <= self.after {
                continue;
            }
            let id = match &touch.row {
                Row::Thread(id) => id,
                Row::Project(id) => {
                    let project = projects.iter_mut().find(|p| p["id"] == **id).map(|p| {
                        let mut project = p.take();
                        let root = str_field(&project, "workspaceRoot").unwrap_or_default();
                        project["repositoryIdentity"] = enrichment::available(root).0;
                        project
                    });
                    items.push(self.sender.project(touch, id, project));
                    continue;
                }
            };
            let Some(shell) = shells.remove(id).filter(|s| s["archivedAt"].is_null()) else {
                self.chains.remove(id);
                items.push(self.sender.removed(touch, id));
                continue;
            };
            // Trimmed snapshots leave out chains a child waking later needs.
            if self.trims.any() {
                if self.chains.needs_snapshot(&shell) {
                    let trims = self.trims;
                    let snapshot = self
                        .engine
                        .read(move |connection| read_subscriber_snapshot(connection, trims))
                        .await?;
                    self.hold_snapshot(snapshot, false, items);
                    if touch.sequence <= self.after {
                        continue;
                    }
                }
                self.chains.hold(&shell);
            }
            items.extend(self.sender.thread(touch, id, shell));
        }
        Ok(())
    }

    /// `enrichmentRefreshes`: one snapshot of the projects at the roots looked up together.
    async fn identified(
        &mut self,
        first: Change,
        changes: &mut broadcast::Receiver<Change>,
    ) -> Option<Vec<Value>> {
        tokio::time::sleep(IDENTITY_BATCH).await;
        let mut roots = vec![first.root.clone()];
        let mut found = HashMap::from([(first.root, first.identity)]);
        while let Ok(change) = changes.try_recv() {
            roots.push(change.root.clone());
            found.insert(change.root, change.identity);
        }
        let (sequence, mut projects) = self
            .engine
            .read(|connection| {
                Ok((
                    latest_application_sequence(connection)?,
                    read_project_shells(connection)?,
                ))
            })
            .await
            .ok()?;
        for project in &mut projects {
            let identity = str_field(project, "workspaceRoot").and_then(|root| found.get(root));
            if let Some(identity) = identity {
                project["repositoryIdentity"] = identity.clone();
            }
        }
        let item = identity_snapshot(sequence, &Value::Array(projects), None, roots);
        Some(self.sender.snapshot(item).into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sender(deltas: bool) -> Sender {
        Sender {
            compact: Compact::default(),
            deltas,
            last_sent: IndexMap::new(),
            enriched: None,
        }
    }

    fn touch(sequence: i64, acknowledges: bool) -> Touch {
        Touch {
            row: Row::Thread("t".into()),
            sequence,
            acknowledges,
        }
    }

    #[test]
    fn an_acknowledged_command_goes_out_even_when_nothing_changed() {
        let shell = json!({"id": "t", "title": "a", "updatedAt": "1"});
        let touched = json!({"id": "t", "title": "a", "updatedAt": "2"});
        let mut plain = sender(false);
        assert!(plain.thread(&touch(1, false), "t", shell.clone()).is_some());
        assert_eq!(plain.thread(&touch(2, false), "t", touched.clone()), None);
        let sent = plain.thread(&touch(3, true), "t", touched.clone()).unwrap();
        assert_eq!(sent["kind"], "thread.updated");

        let mut deltas = sender(true);
        deltas.thread(&touch(1, false), "t", shell);
        assert_eq!(
            deltas.thread(&touch(2, true), "t", touched.clone()),
            Some(
                json!({"kind": "thread.patched", "sequence": 2, "location": "active",
                "threadId": "t", "patch": {"updatedAt": "2"}})
            )
        );
        assert_eq!(
            deltas.thread(&touch(3, true), "t", touched),
            Some(json!({"kind": "cursor", "sequence": 3}))
        );
        // A field that went away cannot be patched.
        let gone = json!({"id": "t", "updatedAt": "2"});
        let sent = deltas.thread(&touch(4, false), "t", gone).unwrap();
        assert_eq!(sent["kind"], "thread.updated");
    }
}
