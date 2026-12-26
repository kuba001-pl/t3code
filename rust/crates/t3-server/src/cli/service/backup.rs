//! The copy of the database an update can go back to (`backupDatabaseOnce` and its neighbours in
//! `serviceLauncher.ts`). It is made after the old server stopped and before the new one starts,
//! and put back when the new one does not get ready.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::state::{create_private_dir, sync_dir};

const SUFFIXES: [&str; 3] = ["", "-wal", "-shm"];
/// Kept in the backup from the first write over the database until the last.
const RESTORE_MARKER: &str = ".restore-pending";
const GIB: f64 = (1024_u64 * 1024 * 1024) as f64;
/// The WAL and its copy may each grow this much while the server still runs.
const WAL_HEADROOM: f64 = 256.0 * 1024.0 * 1024.0;

pub struct Backup<'a> {
    root: PathBuf,
    dir: PathBuf,
    database: &'a Path,
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

fn sync_file(path: &Path) -> io::Result<()> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?
        .sync_all()
}

/// Runs `cp`, which reads the database without this process opening it: closing a file here
/// would let go of SQLite's own locks on it. Ends early once `stop` is set.
fn cp(args: &[&std::ffi::OsStr], stop: &AtomicBool) -> bool {
    let child = Command::new("cp")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return false;
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if !stop.load(Ordering::Relaxed) => {}
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Copies a file, sharing its blocks where the file system can.
fn copy(from: &Path, to: &Path, stop: &AtomicBool) -> io::Result<()> {
    let share = if cfg!(target_os = "macos") {
        "-c"
    } else {
        "--reflink=auto"
    };
    let done = cp(&[share.as_ref(), from.as_os_str(), to.as_os_str()], stop);
    if !done {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("stopped"));
        }
        fs::copy(from, to)?;
    }
    sync_file(to)
}

/// The file a path names in the end, which a restore writes to; SQLite keeps `-wal` beside it.
fn target(path: &Path) -> PathBuf {
    let mut current = path.to_owned();
    for _ in 0..40 {
        if let Ok(real) = fs::canonicalize(&current) {
            return real;
        }
        let Ok(link) = fs::read_link(&current) else {
            break;
        };
        current = current.parent().unwrap_or(Path::new("/")).join(link);
    }
    current
}

/// The space other users may still take on the file system of `dir`, or of its nearest parent.
pub fn free_bytes(dir: &Path) -> Option<u64> {
    let found = dir.ancestors().find(|dir| dir.exists())?;
    let stats = nix::sys::statvfs::statvfs(found).ok()?;
    #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
    Some(u64::from(stats.blocks_available()) * stats.fragment_size() as u64)
}

/// A server's database whose WAL SQLite may not reset while this is held.
pub struct Online {
    snapshot: rusqlite::Connection,
    staging: PathBuf,
    database: PathBuf,
}

impl<'a> Backup<'a> {
    pub fn new(base_dir: &Path, update: &str, database: &'a Path) -> Self {
        let root = base_dir.join("runtime").join("db-backup");
        Self {
            dir: root.join(update),
            root,
            database,
        }
    }

    fn staging(&self) -> PathBuf {
        with_suffix(&self.dir, ".staging")
    }

    /// Whether a copy shares its blocks, tried with a small file from the database's folder.
    fn can_clone(&self) -> bool {
        let name = format!(".clone-probe-{}", uuid::Uuid::new_v4());
        let from = target(self.database).with_file_name(&name);
        let to = self.root.join(&name);
        // Larger than a block, so no file system keeps it inline.
        let share = if cfg!(target_os = "macos") {
            "-c"
        } else {
            "--reflink=always"
        };
        let cloned = fs::write(&from, vec![7; 64 * 1024]).is_ok()
            && cp(
                &[share.as_ref(), from.as_os_str(), to.as_os_str()],
                &AtomicBool::new(false),
            );
        let _ = fs::remove_file(from);
        let _ = fs::remove_file(to);
        cloned
    }

    /// Why there is no room for the copy, asked while the server still runs.
    pub fn blocker(&self) -> io::Result<Option<String>> {
        create_private_dir(&self.root)?;
        // Left by a launcher that was killed: no update is pending now.
        for entry in fs::read_dir(&self.root)?.flatten() {
            if entry.file_name().to_string_lossy().ends_with(".staging") {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        let database = target(self.database);
        let size: u64 = SUFFIXES
            .iter()
            .filter_map(|suffix| fs::metadata(with_suffix(&database, suffix)).ok())
            .map(|file| file.len())
            .sum();
        fs::metadata(&database)?;
        let Some(free) = free_bytes(&self.root) else {
            return Err(io::Error::other("the free space is not known"));
        };
        #[allow(clippy::cast_precision_loss)]
        let (size, free) = (size as f64, free as f64);
        let full = size * 1.05 + WAL_HEADROOM;
        if free >= full {
            return Ok(None);
        }
        // What the new server writes makes a shared copy grow apart.
        let needed = if self.can_clone() {
            GIB.max(size * 0.1)
        } else {
            full
        };
        Ok((free < needed).then(|| {
            format!(
                "Not enough free disk space to back up the database before updating: {:.1} GB needed, {:.1} GB free. Free up disk space and try again. The server was not stopped.",
                needed / GIB,
                free / GIB
            )
        }))
    }

    /// Copies a large database while its server still runs, so that it is away for less long. An
    /// open read keeps the WAL whole; [`Self::finish`] adds it once the server stopped, and it
    /// overrides what the copy caught of a checkpoint. `None` when the offline copy is quick
    /// anyway, or this one failed.
    pub fn start_online(&self, stop: &AtomicBool) -> Option<Online> {
        if self.dir.exists() || self.can_clone() {
            return None;
        }
        let staging = self.staging();
        let _ = fs::remove_dir_all(&staging);
        let started = (|| -> Result<Online, Box<dyn std::error::Error>> {
            create_private_dir(&staging)?;
            let database = fs::canonicalize(self.database)?;
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
            let snapshot = rusqlite::Connection::open_with_flags(&database, flags)?;
            let mode: String = snapshot.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            if !mode.eq_ignore_ascii_case("wal") {
                return Err(format!("journal_mode is {mode}, not wal").into());
            }
            snapshot.execute_batch("BEGIN; SELECT count(*) FROM sqlite_schema;")?;
            let copied = staging.join("database");
            if !cp(&[database.as_os_str(), copied.as_os_str()], stop) {
                return Err("cp failed".into());
            }
            sync_file(&copied)?;
            Ok(Online {
                snapshot,
                staging: staging.clone(),
                database,
            })
        })();
        started
            .inspect_err(|error| {
                eprintln!("[service-launcher] Copying the database while the server runs failed; backing it up offline: {error}");
                let _ = fs::remove_dir_all(&staging);
            })
            .ok()
    }

    pub fn finish(&self, online: Online, stop: &AtomicBool) {
        let finished = (|| {
            let (wal, copied) = (
                with_suffix(&online.database, "-wal"),
                online.staging.join("database-wal"),
            );
            // Without `-shm`: its counters would make SQLite trust pages of the main file.
            if !cp(&[wal.as_os_str(), copied.as_os_str()], stop) {
                return Err(io::Error::other("the WAL could not be copied"));
            }
            sync_file(&copied)?;
            drop(online.snapshot);
            self.publish(&online.staging)
        })();
        if let Err(error) = finished {
            eprintln!(
                "[service-launcher] Copying the database while the server runs failed; backing it up offline: {error}"
            );
            let _ = fs::remove_dir_all(&online.staging);
        }
    }

    fn publish(&self, staging: &Path) -> io::Result<()> {
        sync_dir(staging)?;
        fs::rename(staging, &self.dir)?;
        sync_dir(&self.root)
    }

    /// Copies the database unless a finished copy is there: a trial that started before may have
    /// changed the database since.
    pub fn make(&self, stop: &AtomicBool) -> io::Result<()> {
        if self.dir.exists() {
            return Ok(());
        }
        let staging = self.staging();
        let _ = fs::remove_dir_all(&staging);
        create_private_dir(&staging)?;
        let made = (|| {
            let database = fs::canonicalize(self.database)?;
            for suffix in SUFFIXES {
                let from = with_suffix(&database, suffix);
                if suffix.is_empty() || from.exists() {
                    copy(&from, &staging.join(format!("database{suffix}")), stop)?;
                }
            }
            self.publish(&staging)
        })();
        if made.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        made
    }

    pub fn exists(&self) -> bool {
        self.dir.exists()
    }

    /// Whether putting the copy back was cut short, which leaves a database nobody may open.
    pub fn is_restoring(&self) -> bool {
        self.dir.join(RESTORE_MARKER).exists()
    }

    pub fn restore(&self) -> io::Result<()> {
        // Half a copy would take the database away instead of giving it back.
        if !self.dir.join("database").exists() {
            return Ok(());
        }
        File::create(self.dir.join(RESTORE_MARKER))?.sync_all()?;
        sync_dir(&self.dir)?;
        let database = target(self.database);
        for suffix in SUFFIXES {
            let (from, to) = (
                self.dir.join(format!("database{suffix}")),
                with_suffix(&database, suffix),
            );
            if from.exists() {
                copy(&from, &to, &AtomicBool::new(false))?;
            } else if to.exists() {
                fs::remove_file(&to)?;
            }
        }
        sync_dir(database.parent().unwrap_or(Path::new("/")))
    }

    /// Out of the way at once: a removal that is cut short must not leave half a copy to restore.
    pub fn discard(&self) -> io::Result<()> {
        if self.dir.exists() {
            let staging = self.staging();
            if staging.exists() {
                fs::remove_dir_all(&staging)?;
            }
            fs::rename(&self.dir, &staging)?;
            sync_dir(&self.root)?;
            fs::remove_dir_all(staging)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_comes_back_as_it_was_and_only_the_first_copy_counts() {
        let base = std::env::temp_dir().join(format!("t3-backup-{}", uuid::Uuid::new_v4()));
        let real = base.join("elsewhere/state.sqlite");
        let link = base.join("userdata/state.sqlite");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let write = |value: &str| {
            let db = rusqlite::Connection::open(&real).unwrap();
            db.execute_batch(&format!(
                "PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS t(v); DELETE FROM t; INSERT INTO t VALUES('{value}');"
            ))
            .unwrap();
        };
        let read = || -> String {
            let db = rusqlite::Connection::open(&link).unwrap();
            db.query_row("SELECT v FROM t", [], |row| row.get(0))
                .unwrap()
        };
        let go = AtomicBool::new(false);
        write("before");
        let backup = Backup::new(&base, "u1", &link);
        assert_eq!(backup.blocker().unwrap(), None);
        // The online copy, with a write after it, which only the WAL has.
        if let Some(online) = backup.start_online(&go) {
            write("before the stop");
            backup.finish(online, &go);
        } else {
            write("before the stop");
        }
        backup.make(&go).unwrap();
        write("by the trial");
        backup.make(&go).unwrap();
        backup.restore().unwrap();
        assert!(backup.is_restoring());
        assert_eq!(read(), "before the stop");
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        fs::remove_file(backup.dir.join("database")).unwrap();
        backup.restore().unwrap();
        assert_eq!(read(), "before the stop");
        backup.discard().unwrap();
        assert!(!backup.is_restoring());
        backup.restore().unwrap();
        assert_eq!(read(), "before the stop");
        fs::remove_dir_all(base).unwrap();
    }
}
