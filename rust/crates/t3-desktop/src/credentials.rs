//! The saved server credential: one paired server, kept in the user config dir with owner-only
//! permissions. `T3_DESKTOP_CONFIG_DIR` overrides the location (tests and isolated runs).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedServer {
    /// The HTTP origin the token was issued by.
    pub url: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("T3_DESKTOP_CONFIG_DIR") {
        return Some(PathBuf::from(dir));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("t3code-desktop"))
}

fn credential_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("server.json"))
}

pub fn load() -> Option<SavedServer> {
    let path = credential_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    // A file written by an older build, or copied in, may be readable by others.
    let _ = make_private(&path);
    serde_json::from_str(&text).ok()
}

pub fn save(server: &SavedServer) -> std::io::Result<()> {
    let path = credential_path().ok_or_else(|| std::io::Error::other("no config directory"))?;
    write_private(&path, serde_json::to_string_pretty(server)?.as_bytes())
}

/// Writes `bytes` to `path` all at once: a 0600 temp file beside it, renamed over it, so a crash
/// never leaves a half-written or world-readable credential. A missing directory is made 0700.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("no config directory"))?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("no file name"))?;
    let temp = dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = (|| {
        let mut file = options.open(&temp)?;
        // `mode` only applies to a new file; a stale temp file keeps its own.
        make_private(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

fn make_private(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(path)?.permissions().mode() & 0o777 != 0o600 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// This install's stable id for `server.reportClientActivity` (the web keeps it in
/// `localStorage["t3.backgroundActivity.clientId"]`). Unpersistable: an ephemeral id.
pub fn activity_client_id() -> String {
    let Some(path) = config_dir().map(|dir| dir.join("activity-client-id")) else {
        return "ephemeral-desktop-client".into();
    };
    if let Ok(existing) = std::fs::read_to_string(&path)
        && !existing.trim().is_empty()
    {
        return existing.trim().to_owned();
    }
    let id = uuid::Uuid::new_v4().to_string();
    match write_private(&path, id.as_bytes()) {
        Ok(()) => id,
        Err(_) => "ephemeral-desktop-client".into(),
    }
}

pub fn clear() {
    if let Some(path) = credential_path() {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn the_credential_is_written_whole_and_private() {
        let root = std::env::temp_dir().join(format!("t3-credentials-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let path = root.join("nested/server.json");
        write_private(&path, b"first").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);

        // A file left readable by others is fixed, and a rewrite replaces it whole.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        make_private(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(mode(&path), 0o600);
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, ["server.json"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
