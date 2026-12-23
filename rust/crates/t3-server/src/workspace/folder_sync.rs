//! `ProjectService.syncFolders`: clients read a project's folders off the stored project, so
//! reading one brings its list back in step with the disk, in the background.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::projects::{discover_folders, merge_folders};
use crate::SharedState;
use crate::orchestration::engine::Engine;
use crate::orchestration::runtime::{publish_project_command, read_project_row};

const INTERVAL: Duration = Duration::from_secs(30);

/// A listing asks for every project at once; one scan at a time leaves the disk to others.
static SCANS: Semaphore = Semaphore::const_new(1);

#[derive(Default)]
struct Scans {
    due: HashMap<String, Instant>,
    roots: HashSet<String>,
}

static STATE: LazyLock<Mutex<Scans>> = LazyLock::new(Mutex::default);

fn scans() -> MutexGuard<'static, Scans> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Holds a root's place among those being scanned.
struct Scanning(String);

impl Drop for Scanning {
    fn drop(&mut self) {
        scans().roots.remove(&self.0);
    }
}

fn claim(project_id: &str, root: &str) -> Option<Scanning> {
    let now = Instant::now();
    let mut scans = scans();
    if scans.due.get(project_id).is_some_and(|due| *due > now) || scans.roots.contains(root) {
        return None;
    }
    scans.roots.insert(root.to_owned());
    scans.due.insert(project_id.to_owned(), now + INTERVAL);
    Some(Scanning(root.to_owned()))
}

/// `sameProjectFolders`.
fn same_folders(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(a, b)| {
            a["path"] == b["path"]
                && a["name"] == b["name"]
                && (a["discovered"] == true) == (b["discovered"] == true)
        })
}

/// The list the project should have, when it differs from the stored one.
fn changed(discovered: &[Value], project: &Value) -> Option<Vec<Value>> {
    let stored = project["trackedFolders"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let merged = merge_folders(discovered.to_vec(), stored);
    (!same_folders(&merged, stored)).then_some(merged)
}

async fn sync_project(engine: &Engine, project_id: String) -> Result<(), String> {
    let id = project_id.clone();
    let row = engine
        .read(move |connection| read_project_row(connection, &id))
        .await
        .map_err(|error| error.to_string())?
        .filter(|row| row["deletedAt"].is_null());
    let Some(row) = row else { return Ok(()) };
    let root = row["workspaceRoot"].as_str().unwrap_or_default().to_owned();
    let Some(scanning) = claim(&project_id, &root) else {
        return Ok(());
    };
    let now = crate::time::now_ms();
    let permit = SCANS.acquire().await.map_err(|error| error.to_string())?;
    let scanned = root.clone();
    let discovered = tokio::task::spawn_blocking(move || discover_folders(&scanned))
        .await
        .map_err(|error| error.to_string())?;
    drop(permit);
    drop(scanning);
    if changed(&discovered, &row).is_none() {
        return Ok(());
    }
    // The row was read before the scan: an update since then may have added or removed a folder.
    let decide = move |connection: &Connection| {
        let current = read_project_row(connection, &project_id)?
            .filter(|row| row["deletedAt"].is_null() && row["workspaceRoot"] == root.as_str());
        Ok::<_, rusqlite::Error>(
            current
                .and_then(|current| changed(&discovered, &current))
                .map(|folders| {
                    json!({
                        "type": "project.update",
                        "commandId": format!("project-folders:{project_id}:{now}"),
                        "projectId": project_id,
                        "trackedFolders": folders,
                    })
                }),
        )
    };
    engine
        .write_raw(move |connection| {
            let published = match decide(connection)? {
                Some(command) => publish_project_command(connection, &command)?,
                None => None,
            };
            Ok(((), published))
        })
        .await
        .map_err(|error| error.to_string())
}

/// Brings one project's folders in step, at most every 30 seconds.
pub fn sync(engine: &Arc<Engine>, project_id: &str) {
    let (engine, id) = (engine.clone(), project_id.to_owned());
    tokio::spawn(async move {
        if let Err(error) = sync_project(&engine, id.clone()).await {
            eprintln!("could not sync the folders of project {id}: {error}");
        }
    });
}

/// `ProjectService.snapshot`'s part: every live project.
pub async fn sync_all(state: &SharedState) {
    let ids = state
        .read(|connection| {
            connection
                .prepare(
                    "SELECT project_id FROM projection_projects WHERE deleted_at IS NULL
                     ORDER BY created_at ASC, project_id ASC",
                )?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .unwrap_or_default();
    for id in ids {
        sync(&state.orchestrator.engine, &id);
    }
}
