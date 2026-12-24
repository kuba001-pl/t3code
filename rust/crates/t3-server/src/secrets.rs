//! `<stateDir>/secrets/<name>.bin`, raw bytes, the same store the Node server uses
//! (`apps/server/src/auth/ServerSecretStore.ts`), so both servers sign with one key.

use std::io::Write;
use std::path::{Path, PathBuf};

pub struct SecretStore {
    dir: PathBuf,
}

impl SecretStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    fn path(&self, name: &str) -> PathBuf {
        assert!(
            !name.contains(['/', '\\', '\0']),
            "secret names are plain file names"
        );
        self.dir.join(format!("{name}.bin"))
    }

    /// `get`: the stored bytes, `None` when there are none.
    pub fn get(&self, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.path(name)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn has(&self, name: &str) -> bool {
        self.path(name).exists()
    }

    /// `set`: written to a temporary file, then renamed over the old value.
    pub fn set(&self, name: &str, value: &[u8]) -> std::io::Result<()> {
        create_private_dir(&self.dir)?;
        let path = self.path(name);
        let temp = path.with_file_name(format!("{name}.bin.{}.tmp", uuid::Uuid::new_v4()));
        let written = (|| {
            let mut file = create_private_file(&temp)?;
            file.write_all(value)?;
            file.sync_all()?;
            std::fs::rename(&temp, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written
    }

    /// `create`: fails with `AlreadyExists` when the secret is there already.
    pub fn create(&self, name: &str, value: &[u8]) -> std::io::Result<()> {
        create_private_dir(&self.dir)?;
        create_private_file(&self.path(name))?.write_all(value)
    }

    /// `remove`: a missing secret is already removed.
    pub fn remove(&self, name: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.path(name)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Reads a secret, creating `len` random bytes when it is missing or empty.
    pub fn get_or_create_random(&self, name: &str, len: usize) -> std::io::Result<Vec<u8>> {
        create_private_dir(&self.dir)?;
        let path = self.path(name);
        match std::fs::read(&path) {
            Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
            Ok(_) => std::fs::remove_file(&path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut bytes = vec![0u8; len];
        getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
        let temp = path.with_file_name(format!("{name}.bin.{}.tmp", uuid::Uuid::new_v4()));
        {
            let mut file = create_private_file(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        let linked = std::fs::hard_link(&temp, &path);
        let _ = std::fs::remove_file(&temp);
        match linked {
            Ok(()) => Ok(bytes),
            // Another process won the race: its secret is the one to use.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => std::fs::read(&path),
            Err(error) => Err(error),
        }
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_once_then_reuses_and_replaces_empty_files() {
        let dir = std::env::temp_dir().join(format!("t3-secrets-{}", uuid::Uuid::new_v4()));
        let store = SecretStore::new(dir.clone());
        let first = store
            .get_or_create_random("server-signing-key", 32)
            .unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(
            store
                .get_or_create_random("server-signing-key", 32)
                .unwrap(),
            first
        );
        std::fs::write(dir.join("server-signing-key.bin"), b"").unwrap();
        assert_ne!(
            store
                .get_or_create_random("server-signing-key", 32)
                .unwrap(),
            first
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
