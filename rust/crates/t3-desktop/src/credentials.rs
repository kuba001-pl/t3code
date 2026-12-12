//! The saved server credential: one paired server, kept in the user config dir with owner-only
//! permissions. `T3_DESKTOP_CONFIG_DIR` overrides the location (tests and isolated runs).

use std::io::Write;
use std::path::PathBuf;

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
    let text = std::fs::read_to_string(credential_path()?).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save(server: &SavedServer) -> std::io::Result<()> {
    let path = credential_path().ok_or_else(|| std::io::Error::other("no config directory"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&path)?;
    file.write_all(serde_json::to_string_pretty(server)?.as_bytes())
}

pub fn clear() {
    if let Some(path) = credential_path() {
        let _ = std::fs::remove_file(path);
    }
}
