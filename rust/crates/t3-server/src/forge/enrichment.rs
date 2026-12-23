//! `ProjectEnrichmentService`: the repository identities the shell shows. A read answers with
//! what is known and has the rest looked up behind it, since git can take longer than a shell
//! snapshot may; what a lookup finds reaches the shell streams as a change.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use rusqlite::OptionalExtension as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, broadcast};

use crate::SharedState;

const TTL_MS: i64 = 60_000;
const MAX_PENDING: usize = 512;
const CONCURRENCY: usize = 4;

#[derive(Debug, Clone)]
pub struct Change {
    pub root: String,
    pub identity: Value,
}

#[derive(Default)]
struct Held {
    resolved: HashMap<String, (i64, Value)>,
    /// Outlives `resolved`, so an expired identity still reads as its last value.
    last: HashMap<String, Value>,
    pending: HashSet<String>,
    /// Bumped by `invalidate`, so a lookup it overtook does not store its result.
    generation: HashMap<String, u64>,
}

struct Enrichment {
    held: Mutex<Held>,
    changes: broadcast::Sender<Change>,
    lane: Semaphore,
}

fn enrichment() -> &'static Enrichment {
    static ENRICHMENT: OnceLock<Enrichment> = OnceLock::new();
    ENRICHMENT.get_or_init(|| Enrichment {
        held: Mutex::default(),
        changes: broadcast::channel(256).0,
        lane: Semaphore::new(CONCURRENCY),
    })
}

fn lock() -> std::sync::MutexGuard<'static, Held> {
    enrichment().held.lock().expect("project enrichment")
}

pub fn subscribe() -> broadcast::Receiver<Change> {
    enrichment().changes.subscribe()
}

/// `peek`: the identity held for `root`, and whether a lookup answered it recently.
fn peek(held: &Held, root: &str) -> (Value, bool) {
    match held.resolved.get(root) {
        Some((at, identity)) if crate::time::now_ms() - at < TTL_MS => (identity.clone(), true),
        _ => (held.last.get(root).cloned().unwrap_or(Value::Null), false),
    }
}

/// `getAvailable`: what is known now, asking for a lookup when that is missing or old.
pub fn available(root: &str) -> (Value, bool) {
    let mut held = lock();
    let (identity, resolved) = peek(&held, root);
    if !resolved && held.pending.len() < MAX_PENDING && held.pending.insert(root.to_owned()) {
        let root = root.to_owned();
        tokio::spawn(async move {
            let _permit = enrichment().lane.acquire().await.expect("never closed");
            look_up(&root).await;
            lock().pending.remove(&root);
        });
    }
    (identity, resolved)
}

async fn look_up(root: &str) {
    let generation = lock().generation.get(root).copied();
    let identity = super::identity::resolve(root).await.unwrap_or(Value::Null);
    {
        let mut held = lock();
        if held.generation.get(root).copied() == generation {
            let now = crate::time::now_ms();
            held.resolved
                .insert(root.to_owned(), (now, identity.clone()));
            if identity.is_null() {
                held.last.remove(root);
            } else {
                held.last.insert(root.to_owned(), identity.clone());
            }
        }
    }
    let _ = enrichment().changes.send(Change {
        root: root.to_owned(),
        identity,
    });
}

/// `invalidate`: the root reads as unknown until it is looked up again.
pub fn invalidate(root: &str) {
    let mut held = lock();
    held.resolved.remove(root);
    held.last.remove(root);
    *held.generation.entry(root.to_owned()).or_default() += 1;
}

/// `refreshRepositoryIdentity`: reads the remotes again and announces the identity found.
pub async fn refresh(root: &str) {
    if super::identity::resolve_fresh(root).await.is_none() {
        return;
    }
    lock().resolved.remove(root);
    look_up(root).await;
}

/// `refreshMissingRepositoryIdentity`: a turn can add the first remote (`git remote add`,
/// `gh repo create --push`), which the caches would keep reporting as missing for a minute.
pub async fn refresh_missing(state: &SharedState, thread_id: &str) {
    let id = thread_id.to_owned();
    let project = state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT project.project_id, project.workspace_root FROM projection_projects project
                     JOIN orchestration_v2_projection_threads thread
                       ON thread.project_id = project.project_id
                     WHERE thread.thread_id = ?1 AND project.deleted_at IS NULL",
                    [id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
        })
        .await;
    let Ok(Some((project_id, root))) = project else {
        return;
    };
    crate::workspace::folder_sync::sync(&state.orchestrator.engine, &project_id);
    if super::identity::resolve(&root).await.is_none() {
        refresh(&root).await;
    }
}

/// `enrichProjectShells`: fills the identities in, and names the roots a lookup answered.
pub fn enrich(projects: &mut Value) -> Vec<String> {
    let mut resolved_roots = Vec::new();
    for project in projects.as_array_mut().into_iter().flatten() {
        let Some(root) = project["workspaceRoot"].as_str().map(str::to_owned) else {
            continue;
        };
        let (identity, resolved) = available(&root);
        project["repositoryIdentity"] = identity;
        if resolved {
            resolved_roots.push(root);
        }
    }
    resolved_roots
}

/// `projectIdentitiesDigest`.
pub fn digest(projects: &Value) -> String {
    let mut hash = Sha256::new();
    for project in projects.as_array().into_iter().flatten() {
        hash.update(json!([project["id"], project["repositoryIdentity"]]).to_string());
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash.finalize())
}
