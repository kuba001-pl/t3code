//! The first start after T3 Code before 0.1: `statev2.sqlite` begins as a copy of `state.sqlite`
//! (`initializeV2Database.ts`), which then takes the migrations. The old file is only read, so the
//! old version still works with it.

use std::fs;
use std::io;
use std::path::Path;

use nix::sys::signal::kill;
use nix::unistd::Pid;
use rusqlite::{Connection, OpenFlags};

const PREFIX: &str = ".v2-import-";

#[derive(Debug, thiserror::Error)]
#[error(
    "Could not copy the V1 database at {from} to {to}. The V1 database has not been migrated. {cause}"
)]
pub struct ImportError {
    from: String,
    to: String,
    cause: String,
}

/// Removes copies whose process ended before it was done. The first ones carried no process id.
fn remove_abandoned(folder: &Path) -> io::Result<()> {
    for entry in fs::read_dir(folder)?.flatten() {
        let name = entry.file_name();
        let Some(rest) = name.to_str().and_then(|name| name.strip_prefix(PREFIX)) else {
            continue;
        };
        let (pid, random) = rest.split_once('-').unwrap_or(("", rest));
        let is_ours = random.len() == 6 && random.bytes().all(|byte| byte.is_ascii_alphanumeric());
        let runs = pid.parse().is_ok_and(|pid: i32| {
            pid > 0 && kill(Pid::from_raw(pid), None) != Err(nix::errno::Errno::ESRCH)
        });
        if is_ours && !runs {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn copy(from: &Path, to: &Path, folder: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let temporary = tempfile::Builder::new()
        .prefix(&format!("{PREFIX}{}-", std::process::id()))
        .rand_bytes(6)
        .tempdir_in(folder)?;
    let snapshot = temporary.path().join("snapshot.sqlite");
    let source = Connection::open_with_flags(from, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // The copy takes this setting over, and then gives space back that is no longer used.
    if source.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))? == 0 {
        source.execute_batch("PRAGMA auto_vacuum = INCREMENTAL")?;
    }
    let name = snapshot.to_str().ok_or("the path is not valid text")?;
    source.execute("VACUUM INTO ?1", [name])?;
    fs::File::open(&snapshot)?.sync_all()?;
    match fs::hard_link(&snapshot, to) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        // Not every file system has links.
        Err(_) if !to.try_exists()? => fs::rename(&snapshot, to)?,
        result => result?,
    }
    fs::File::open(folder)?.sync_all()?;
    Ok(())
}

/// Makes `database` from the V1 one beside it, when only that exists.
pub fn begin(database: &Path) -> Result<(), ImportError> {
    let Some(folder) = database.parent() else {
        return Ok(());
    };
    let from = folder.join("state.sqlite");
    let _ = remove_abandoned(folder);
    let is_needed = || io::Result::Ok(!database.try_exists()? && from.try_exists()?);
    let result = match is_needed() {
        Ok(false) => return Ok(()),
        Ok(true) => copy(&from, database, folder).map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    result.map_err(|cause| ImportError {
        from: from.display().to_string(),
        to: database.display().to_string(),
        cause,
    })
}
