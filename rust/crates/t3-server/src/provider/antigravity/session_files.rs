//! What a session T3 only opened to ask something leaves in the profile
//! (`AntigravitySessionFiles.ts`), and the runtime copies of launches that are over.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::orchestration::native_child_work::records;

const MAX_METADATA: i64 = 1024 * 1024;

/// The workspaces the session's own database names, `None` when it cannot be told.
fn workspaces(profile: &Path, session: &str) -> Option<Vec<PathBuf>> {
    let database = format!("{session}.db");
    let path = records::managed_path(
        &fs::canonicalize(profile).ok()?,
        &["antigravity-acp", "conversations", &database],
        true,
    )?;
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    connection.busy_timeout(Duration::from_millis(100)).ok()?;
    let blobs: Vec<Vec<u8>> = connection
        .prepare("SELECT data FROM trajectory_metadata_blob WHERE length(data) <= ?1 LIMIT 2")
        .ok()?
        .query_map([MAX_METADATA], |row| row.get(0))
        .ok()?
        .collect::<Result<_, _>>()
        .ok()?;
    let [blob] = blobs.as_slice() else {
        return None;
    };
    let text = |bytes: &[u8]| {
        std::str::from_utf8(bytes)
            .ok()
            .map(|text| text.trim().to_owned())
    };
    let mut uris = Vec::new();
    for workspace in records::all(blob, 1)? {
        for uri in records::all(workspace, 1)? {
            uris.push(text(uri)?);
        }
    }
    for uri in records::all(blob, 7)? {
        uris.push(text(uri)?);
    }
    for owner in records::all(blob, 6)? {
        let owner = text(owner)?;
        if !owner.is_empty() {
            if owner != session {
                return None;
            }
            break;
        }
    }
    let paths = uris
        .iter()
        .filter(|uri| !uri.is_empty())
        .map(|uri| url::Url::parse(uri).ok()?.to_file_path().ok())
        .collect::<Option<Vec<_>>>()?;
    (!paths.is_empty()).then_some(paths)
}

fn belongs_to(profile: &Path, session: &str, cwd: &Path) -> io::Result<bool> {
    let sidecar = profile
        .join("antigravity-acp/conversations")
        .join(format!("{session}.meta"));
    if sidecar.exists() {
        let metadata: Value = serde_json::from_str(&fs::read_to_string(sidecar)?)?;
        return Ok(metadata["cwd"].as_str().map(Path::new) == Some(cwd));
    }
    // The CLI since 1.5 writes no sidecar.
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    Ok(workspaces(profile, session)
        .is_some_and(|paths| paths.iter().all(|path| real(path) == real(cwd))))
}

fn remove_if_present(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// `removeAntigravitySessionFiles`, once the process is gone. The temporary folder it ran in
/// proves that the session is T3's own.
pub(super) fn remove(profile: &Path, session: &str, cwd: &Path) {
    if !records::is_native_id(session) {
        return;
    }
    let clean = || -> io::Result<()> {
        if !belongs_to(profile, session, cwd)? {
            return Ok(());
        }
        let acp = profile.join("antigravity-acp");
        for suffix in [".db", ".db-wal", ".db-shm", ".db-journal", ".meta"] {
            let file = acp.join("conversations").join(format!("{session}{suffix}"));
            remove_if_present(fs::remove_file(file))?;
        }
        remove_if_present(fs::remove_dir_all(acp.join("brain").join(session)))?;
        let notes = acp.join("annotations").join(format!("{session}.pbtxt"));
        remove_if_present(fs::remove_file(notes))
    };
    if let Err(error) = clean() {
        eprintln!("antigravity: Could not remove temporary Antigravity session files: {error}");
    }
}

/// `retireAntigravityRuntimeTempDirs`: moves what earlier launches unpacked aside, and returns
/// what is left to delete.
pub(super) fn retire_runtime_temp(directory: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (directory.parent(), directory.file_name()) else {
        return Vec::new();
    };
    let prefix = format!("{}.old-", name.to_string_lossy());
    if directory.exists() {
        let moved = tempfile::Builder::new()
            .prefix(&prefix)
            .tempdir_in(parent)
            .and_then(|retired| fs::rename(directory, retired.keep().join("runtime")));
        if moved.is_err() && fs::remove_dir_all(directory).is_err() {
            eprintln!("antigravity: Could not remove leftover Antigravity runtime temp files.");
        }
    }
    fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect()
}
