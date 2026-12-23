//! Live deltas after a stream's snapshot (`ShellStream.ts`, `ThreadStream.ts`): a subscription
//! is taken before the snapshot is read, and anything at or before the snapshot's sequence is
//! skipped, so no commit falls between the two.
//!
//! Shell rows go out whole (`thread.updated`): the shell's `compact*`/`accept*` opt-ins are not
//! honored. Thread events go out as `event` items, which `thread_stream` encodes per subscriber.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use super::PROJECTION_SCHEMA_VERSION;
use super::engine::{Engine, Published};
use super::shell::{latest_application_sequence, read_project_shells, read_thread_shell};
use super::shell_trim::{Chains, Trims, read_subscriber_snapshot};
use crate::forge::enrichment::{self, Change};

/// Unchanged shells are resent after this, so a skipped delta cannot strand a resume cursor.
const UNCHANGED_THREAD_SHELL_RESEND: Duration = Duration::from_secs(5);

/// Identities found within this time go out together.
const IDENTITY_BATCH: Duration = Duration::from_millis(25);

pub type Chunks = mpsc::UnboundedReceiver<Vec<Value>>;

fn without_updated_at(shell: &Value) -> Value {
    let mut shell = shell.clone();
    if let Value::Object(object) = &mut shell {
        object.remove("updatedAt");
    }
    shell
}

/// The shell stream's own state after its snapshot.
struct ShellStream {
    engine: Arc<Engine>,
    after: i64,
    trims: Trims,
    chains: Chains,
    last_sent: HashMap<String, (Value, Instant)>,
    /// The last snapshot of looked-up identities, which an unchanged one does not repeat.
    enriched: Option<(Vec<String>, Value)>,
}

/// Shell items for commits after `after`, and for repository identities found since. `chains`
/// are the rows of the snapshot the client has.
pub fn shell(
    engine: Arc<Engine>,
    mut published: broadcast::Receiver<Arc<Published>>,
    mut identities: broadcast::Receiver<Change>,
    after: i64,
    trims: Trims,
    chains: Chains,
) -> Chunks {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut stream = ShellStream {
        engine,
        after,
        trims,
        chains,
        last_sent: HashMap::new(),
        enriched: None,
    };
    tokio::spawn(async move {
        loop {
            let items = tokio::select! {
                biased;
                // A subscriber that fell behind ends its stream; the client resubscribes.
                message = published.recv() => match message {
                    Ok(message) => stream.committed(&message).await,
                    Err(_) => break,
                },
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
    rx
}

impl ShellStream {
    /// The items of one commit; `None` ends the stream.
    async fn committed(&mut self, message: &Published) -> Option<Vec<Value>> {
        let (thread_id, events) = match message {
            Published::Thread { thread_id, events } => (thread_id, events),
            Published::Project {
                sequence,
                project_id,
            } => return Some(self.project(*sequence, project_id).await),
        };
        let Some(sequence) = events
            .last()
            .map(|e| e.sequence)
            .filter(|s| *s > self.after)
        else {
            return Some(Vec::new());
        };
        let id = thread_id.clone();
        let read = self
            .engine
            .read(move |connection| read_thread_shell(connection, &id))
            .await;
        let shell = match read {
            Ok(shell) => shell.filter(|shell| shell["archivedAt"].is_null()),
            Err(error) => {
                eprintln!("shell stream: {error}");
                return Some(Vec::new());
            }
        };
        let Some(shell) = shell else {
            self.last_sent.remove(thread_id);
            self.chains.remove(thread_id);
            return Some(vec![json!({"kind": "thread.removed", "sequence": sequence,
                "location": "active", "threadId": thread_id})]);
        };
        let comparable = without_updated_at(&shell);
        if let Some((previous, sent_at)) = self.last_sent.get(thread_id)
            && *previous == comparable
            && sent_at.elapsed() < UNCHANGED_THREAD_SHELL_RESEND
        {
            return Some(Vec::new());
        }
        let mut items = Vec::new();
        // Trimmed snapshots leave out chains a child waking later needs.
        if self.trims.any() && self.chains.needs_snapshot(&shell) {
            let trims = self.trims;
            let mut snapshot = self
                .engine
                .read(move |connection| read_subscriber_snapshot(connection, trims))
                .await
                .ok()?;
            enrichment::enrich(&mut snapshot["projects"]);
            self.chains = Chains::of(&snapshot);
            self.last_sent.clear();
            self.enriched = None;
            self.after = snapshot["snapshotSequence"].as_i64().unwrap_or(self.after);
            items.push(json!({"kind": "snapshot", "snapshot": snapshot}));
            if sequence <= self.after {
                return Some(items);
            }
        }
        self.chains.hold(&shell);
        self.last_sent
            .insert(thread_id.clone(), (comparable, Instant::now()));
        items.push(json!({"kind": "thread.updated", "sequence": sequence,
            "location": "active", "thread": shell}));
        Some(items)
    }

    async fn project(&mut self, sequence: i64, project_id: &str) -> Vec<Value> {
        if sequence <= self.after {
            return Vec::new();
        }
        let Ok(projects) = self.engine.read(read_project_shells).await else {
            return Vec::new();
        };
        self.enriched = None;
        vec![match projects.into_iter().find(|p| p["id"] == project_id) {
            Some(mut project) => {
                let root = project["workspaceRoot"].as_str().unwrap_or_default();
                project["repositoryIdentity"] = enrichment::available(root).0;
                json!({"kind": "project.updated", "sequence": sequence, "project": project})
            }
            None => {
                json!({"kind": "project.removed", "sequence": sequence, "projectId": project_id})
            }
        }]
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
            if !found.contains_key(&change.root) {
                roots.push(change.root.clone());
            }
            found.insert(change.root, change.identity);
        }
        let (sequence, projects) = self
            .engine
            .read(|connection| {
                Ok((
                    latest_application_sequence(connection)?,
                    read_project_shells(connection)?,
                ))
            })
            .await
            .ok()?;
        let projects: Vec<Value> = projects
            .into_iter()
            .filter_map(|mut project| {
                let identity = found.get(project["workspaceRoot"].as_str()?)?;
                project["repositoryIdentity"] = identity.clone();
                Some(project)
            })
            .collect();
        let item = identity_snapshot(sequence, Value::Array(projects), &roots);
        roots.sort();
        let sent = (roots, item["snapshot"]["projects"].clone());
        if self.enriched.as_ref() == Some(&sent) {
            return Some(Vec::new());
        }
        self.enriched = Some(sent);
        Some(vec![item])
    }
}

/// A shell snapshot that only says which repositories the projects at `roots` are.
fn identity_snapshot(sequence: i64, projects: Value, roots: &[String]) -> Value {
    json!({
        "kind": "snapshot",
        "snapshot": {
            "schemaVersion": PROJECTION_SCHEMA_VERSION,
            "snapshotSequence": sequence,
            "projects": projects,
            "threads": [],
            "archivedThreads": [],
        },
        "resolvedRepositoryIdentityRoots": roots,
    })
}

/// `shellStreamItemsFromInitialSnapshot`: the snapshot, and for roots that name no repository a
/// marked one, which clears an identity the client still holds for them.
pub fn initial_shell(mut snapshot: Value) -> Vec<Value> {
    let resolved = enrichment::enrich(&mut snapshot["projects"]);
    let mut cleared: Vec<String> = Vec::new();
    let mut projects: Vec<Value> = Vec::new();
    for project in snapshot["projects"].as_array().into_iter().flatten() {
        let root = project["workspaceRoot"].as_str().unwrap_or_default();
        if project["repositoryIdentity"].is_null() && resolved.iter().any(|r| r == root) {
            if !cleared.iter().any(|r| r == root) {
                cleared.push(root.to_owned());
            }
            projects.push(project.clone());
        }
    }
    let sequence = snapshot["snapshotSequence"].as_i64().unwrap_or_default();
    let mut items = vec![json!({"kind": "snapshot", "snapshot": snapshot})];
    if !cleared.is_empty() {
        items.push(identity_snapshot(
            sequence,
            Value::Array(projects),
            &cleared,
        ));
    }
    items
}

/// One thread's events after `after`, as `event` items.
pub fn thread(
    mut published: broadcast::Receiver<Arc<Published>>,
    thread_id: String,
    after: i64,
) -> Chunks {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let Ok(message) = published.recv().await else {
                break;
            };
            let Published::Thread {
                thread_id: committed,
                events,
            } = message.as_ref()
            else {
                continue;
            };
            if *committed != thread_id {
                continue;
            }
            let items: Vec<Value> = events
                .iter()
                .filter(|stored| stored.sequence > after)
                .map(|stored| {
                    json!({"kind": "event", "sequence": stored.sequence, "event": wire_event(&stored.event)})
                })
                .collect();
            if !items.is_empty() && tx.send(items).is_err() {
                break;
            }
        }
    });
    rx
}

/// `projectDomainEventForWire`, plus the decoding defaults the RPC encoder fills.
fn wire_event(event: &super::sink::Event) -> Value {
    let mut wire = event.wire();
    let projected = wire_payload(event.kind, &wire["payload"]);
    if let Some(projected) = projected {
        wire["payload"] = projected;
    }
    wire
}

/// The payload of an event of `kind` as the wire carries it, when that differs from the stored one.
pub(super) fn wire_payload(kind: &str, payload: &Value) -> Option<Value> {
    match kind {
        "turn-item.updated" => Some(super::wire::project_turn_item(payload)),
        "context-handoff.updated" => Some(super::wire::project_context_handoff(payload)),
        "checkpoint.captured" => Some(super::wire::project_rewind_checkpoint(payload)),
        "provider-session.attached" | "provider-session.updated" => {
            Some(super::sink::session_row(payload))
        }
        "provider-thread.updated" => {
            let mut row = payload.clone();
            super::thread::decode_provider_thread(&mut row);
            Some(row)
        }
        _ => None,
    }
}
