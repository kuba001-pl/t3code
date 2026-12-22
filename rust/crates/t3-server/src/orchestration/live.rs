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

use super::engine::{Engine, Published};
use super::shell::{read_project_shells, read_thread_shell};
use super::shell_trim::{Chains, Trims, read_subscriber_snapshot};

/// Unchanged shells are resent after this, so a skipped delta cannot strand a resume cursor.
const UNCHANGED_THREAD_SHELL_RESEND: Duration = Duration::from_secs(5);

pub type Chunks = mpsc::UnboundedReceiver<Vec<Value>>;

fn without_updated_at(shell: &Value) -> Value {
    let mut shell = shell.clone();
    if let Value::Object(object) = &mut shell {
        object.remove("updatedAt");
    }
    shell
}

/// Shell items for commits after `after`. `chains` are the rows of the snapshot the client has.
pub fn shell(
    engine: Arc<Engine>,
    mut published: broadcast::Receiver<Arc<Published>>,
    mut after: i64,
    trims: Trims,
    mut chains: Chains,
) -> Chunks {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut last_sent: HashMap<String, (Value, Instant)> = HashMap::new();
        loop {
            // A subscriber that fell behind ends its stream; the client resubscribes.
            let Ok(message) = published.recv().await else {
                break;
            };
            let item = match message.as_ref() {
                Published::Thread { thread_id, events } => {
                    let Some(sequence) = events.last().map(|e| e.sequence) else {
                        continue;
                    };
                    if sequence <= after {
                        continue;
                    }
                    let id = thread_id.clone();
                    let shell = engine
                        .read(move |connection| read_thread_shell(connection, &id))
                        .await;
                    match shell {
                        Ok(Some(shell)) if shell["archivedAt"].is_null() => {
                            let comparable = without_updated_at(&shell);
                            if let Some((previous, sent_at)) = last_sent.get(thread_id)
                                && *previous == comparable
                                && sent_at.elapsed() < UNCHANGED_THREAD_SHELL_RESEND
                            {
                                continue;
                            }
                            // Trimmed snapshots leave out chains a child waking later needs.
                            if trims.any() && chains.needs_snapshot(&shell) {
                                let snapshot = engine
                                    .read(move |connection| {
                                        read_subscriber_snapshot(connection, trims)
                                    })
                                    .await;
                                let Ok(snapshot) = snapshot else { break };
                                chains = Chains::of(&snapshot);
                                last_sent.clear();
                                after = snapshot["snapshotSequence"].as_i64().unwrap_or(after);
                                let item = json!({"kind": "snapshot", "snapshot": snapshot});
                                if tx.send(vec![item]).is_err() {
                                    break;
                                }
                                if sequence <= after {
                                    continue;
                                }
                            }
                            chains.hold(&shell);
                            last_sent.insert(thread_id.clone(), (comparable, Instant::now()));
                            json!({"kind": "thread.updated", "sequence": sequence,
                                "location": "active", "thread": shell})
                        }
                        Ok(_) => {
                            last_sent.remove(thread_id);
                            chains.remove(thread_id);
                            json!({"kind": "thread.removed", "sequence": sequence,
                                "location": "active", "threadId": thread_id})
                        }
                        Err(error) => {
                            eprintln!("shell stream: {error}");
                            continue;
                        }
                    }
                }
                Published::Project {
                    sequence,
                    project_id,
                } => {
                    if *sequence <= after {
                        continue;
                    }
                    let projects = engine.read(read_project_shells).await;
                    let Ok(projects) = projects else { continue };
                    match projects.into_iter().find(|p| p["id"] == json!(project_id)) {
                        Some(project) => {
                            json!({"kind": "project.updated", "sequence": sequence, "project": project})
                        }
                        None => {
                            json!({"kind": "project.removed", "sequence": sequence, "projectId": project_id})
                        }
                    }
                }
            };
            if tx.send(vec![item]).is_err() {
                break;
            }
        }
    });
    rx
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
