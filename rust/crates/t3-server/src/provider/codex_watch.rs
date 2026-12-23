//! `authChanges` of `CodexDriver.ts`: `codex login` and `codex logout` rewrite `auth.json` outside
//! T3, so an enabled instance is checked again when that file changes in its home.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use super::codex_home::{self, Layout};
use super::{Providers, lock};

const SETTLE: Duration = Duration::from_millis(250);
const MISSING_HOME_POLL: Duration = Duration::from_secs(1);

/// The watch of each instance.
static WATCHES: LazyLock<Mutex<HashMap<String, AbortHandle>>> = LazyLock::new(Mutex::default);

/// Follows the home an instance has now. One that is off, gone or not Codex's is not followed.
pub(super) fn follow(providers: &Arc<Providers>, instance_id: &str) {
    let home = watched_home(providers, instance_id);
    let next = home.map(|home| {
        let (changed, mut changes) = mpsc::unbounded_channel();
        let providers = providers.clone();
        let id = instance_id.to_owned();
        tokio::spawn(async move {
            let check = async {
                while changes.recv().await.is_some() {
                    while let Ok(Some(())) = tokio::time::timeout(SETTLE, changes.recv()).await {}
                    providers.status.codex_helpers.forget(&id);
                    providers.status.refresh_only(Some(&id)).await;
                }
            };
            tokio::join!(watch_home(home, changed), check);
        })
        .abort_handle()
    });
    let mut watches = lock(&WATCHES);
    let previous = match next {
        Some(next) => watches.insert(instance_id.to_owned(), next),
        None => watches.remove(instance_id),
    };
    if let Some(previous) = previous {
        previous.abort();
    }
}

fn watched_home(providers: &Arc<Providers>, instance_id: &str) -> Option<PathBuf> {
    let (driver, entry) = super::setup::instance(providers, instance_id)?;
    let runs = driver == "codex"
        && crate::server_config::instance_enabled(instance_id, Some(&entry))
        && entry["config"]["setupMode"] != Value::from("managed")
        && codex_home::blocked(&entry).is_none();
    let layout = runs.then(|| Layout::of(&entry))?;
    Some(layout.effective.unwrap_or(layout.shared))
}

type Events = mpsc::UnboundedReceiver<()>;

/// Reports the changes in `folder` to entries named `name`; reads are none.
fn watch_entry(folder: &Path, name: &OsStr) -> notify::Result<(RecommendedWatcher, Events)> {
    let (tx, events) = mpsc::unbounded_channel();
    let name = name.to_owned();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Ok(event) = event
            && !event.kind.is_access()
            && event
                .paths
                .iter()
                .any(|path| path.file_name() == Some(&name))
        {
            let _ = tx.send(());
        }
    })?;
    watcher.watch(folder, RecursiveMode::NonRecursive)?;
    Ok((watcher, events))
}

/// `watchDirectoryReplacements`: a watch follows the folder it opened, so a home that was replaced
/// is watched anew.
async fn watch_home(home: PathBuf, changed: mpsc::UnboundedSender<()>) {
    let identity = || {
        let info = std::fs::metadata(&home).ok()?;
        Some((info.dev(), info.ino(), info.created().ok()))
    };
    let parent = match (home.parent(), home.file_name()) {
        (Some(folder), Some(name)) => watch_entry(folder, name),
        _ => return,
    };
    let mut parent = parent
        .inspect_err(|error| eprintln!("provider: cannot watch beside the Codex home: {error}"))
        .ok();
    let mut known = identity();
    let mut replaced = false;
    loop {
        let contents = watch_contents(&home, replaced, &changed);
        let moved = async {
            let Some((_, events)) = &mut parent else {
                return std::future::pending().await;
            };
            while events.recv().await.is_some() {
                let current = identity();
                if current != known {
                    known = current;
                    return;
                }
            }
            std::future::pending().await
        };
        tokio::select! {
            () = moved => replaced = true,
            () = contents => return,
        }
    }
}

/// Reports each change of `auth.json`. A missing home is waited for; what was written in it
/// before its watch began, or in a replaced one, takes a check of its own (`recheck`).
async fn watch_contents(home: &Path, mut recheck: bool, changed: &mpsc::UnboundedSender<()>) {
    let (_watcher, mut events) = loop {
        match watch_entry(home, OsStr::new("auth.json")) {
            Ok(watch) => break watch,
            Err(error) if is_missing(&error) => {
                while !home.exists() {
                    tokio::time::sleep(MISSING_HOME_POLL).await;
                }
                recheck = true;
            }
            Err(error) => {
                eprintln!("provider: cannot watch the Codex home: {error}");
                return std::future::pending().await;
            }
        }
    };
    if recheck {
        let _ = changed.send(());
    }
    while events.recv().await.is_some() {
        let _ = changed.send(());
    }
}

fn is_missing(error: &notify::Error) -> bool {
    match &error.kind {
        notify::ErrorKind::PathNotFound => true,
        notify::ErrorKind::Io(error) => error.kind() == ErrorKind::NotFound,
        _ => false,
    }
}
