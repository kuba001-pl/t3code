//! `t3 doctor` (`cli/doctor.ts`): inspects a T3 home's database and settings, and repairs the
//! database.

use std::io::IsTerminal as _;
use std::path::Path;
use std::time::Instant;

use crate::config::ServerConfig;
use crate::host::managed_policy;
use crate::host::settings_file::SettingsFile;
use crate::ownership::{Ownership, OwnershipError};
use crate::persistence::offline::{self, RepairError, Status};

use super::output::fixed;
use super::parser::Args;
use super::prompt::{Choice, SelectWords, multi_select};
use super::running_server::live_runtime_state;
use super::service::manager::Host;
use super::service::service_of;
use super::{Failure, Outcome, home};

/// `DATABASE_COMPACTION_RECOMMENDED_BYTES`.
const RECOMMENDED_BYTES: i64 = 1024 * 1024 * 1024;

/// `formatDatabaseBytes`: the unit is picked after rounding, so a size just under 1 GiB reads
/// "1.00 GiB", not "1024.0 MiB".
fn bytes(bytes: f64) -> String {
    let mebibytes = fixed(bytes / 1024_f64.powi(2), 1);
    let kibibytes = (bytes / 1024.0).ceil();
    if mebibytes.parse::<f64>().is_ok_and(|size| size >= 1024.0) {
        format!("{} GiB", fixed(bytes / 1024_f64.powi(3), 2))
    } else if kibibytes >= 1024.0 {
        format!("{mebibytes} MiB")
    } else {
        format!("{kibibytes} KiB")
    }
}

fn elapsed(since: Instant) -> String {
    let seconds = since.elapsed().as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// The server only logs this and runs on defaults, which hides every custom provider.
fn report_settings_file(path: &Path) {
    let Ok(text) = std::fs::read(path) else {
        return;
    };
    if let Some(reason) = SettingsFile::parse(&String::from_utf8_lossy(&text)).failure {
        println!(
            "Settings file rejected: {}\n  T3 Code is using default settings and cannot save changes until this file is fixed:\n  {}",
            path.display(),
            reason.replace('\n', "\n  ")
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Repair {
    Database,
    Legacy,
}

struct Offer {
    repair: Repair,
    title: &'static str,
    description: String,
    recommended: bool,
}

impl Offer {
    fn title(&self) -> String {
        let note = if self.recommended {
            " (recommended)"
        } else {
            ""
        };
        format!("{}{note}", self.title)
    }
}

fn report(status: &Status) -> Vec<Offer> {
    let size = bytes(status.database_bytes as f64);
    println!(
        "Database: {size}, {} reclaimable.",
        bytes(status.reclaimable_bytes as f64)
    );
    if let Some(legacy) = status.legacy_bytes {
        println!(
            "Database from before 0.1.0: {}, kept for rolling back.",
            bytes(legacy as f64)
        );
        match status.legacy_only {
            None => println!(
                "  Could not check for missing projects or threads. Keep the old database."
            ),
            Some(missing) if missing.any() => println!(
                "  The current database is missing legacy records. Projects missing: {}. Threads missing: {}. Keep the old database for recovery.",
                missing.projects, missing.threads
            ),
            Some(_) => {}
        }
    }
    let mut offers = Vec::new();
    if !status.shrinks_itself || status.reclaimable_bytes != 0 {
        let what = if status.shrinks_itself {
            "Returns unused space to disk."
        } else {
            "Returns unused space to disk and turns on automatic shrinking."
        };
        offers.push(Offer {
            repair: Repair::Database,
            title: "Reclaim database space",
            description: format!(
                "{what}\n  Rewrites the whole {size} database, which can take more than an hour on a large database or slow disk.\n  Pauses the background service, if installed, while it runs and may need temporary disk space."
            ),
            recommended: !status.shrinks_itself || status.reclaimable_bytes >= RECOMMENDED_BYTES,
        });
    }
    if let (Some(legacy), Some(missing)) = (status.legacy_bytes, status.legacy_only)
        && !missing.any()
    {
        offers.push(Offer {
            repair: Repair::Legacy,
            title: "Delete the database from before 0.1.0",
            description: format!(
                "Frees {}.\n  Warning: after this, a T3 Code version before 0.1.0 starts with no threads or settings, so you can no longer roll back.",
                bytes(legacy as f64)
            ),
            recommended: false,
        });
    }
    offers
}

fn repair_failure(error: &RepairError, tag: &'static str) -> Failure {
    match error {
        RepairError::InUse => Failure::error("DatabaseInUseError", error),
        RepairError::Refused(_) => Failure::error(tag, error),
    }
}

/// Holds the server lock, which refuses a server launched mid-repair, such as one started over
/// SSH.
fn lock_home(config: &ServerConfig) -> Result<Ownership, Failure> {
    Ownership::acquire(&config.state_dir).map_err(|error| match error {
        OwnershipError::AlreadyRunning(_) => {
            let owner = live_runtime_state(&config.state_dir);
            let message = match owner.as_ref().and_then(|state| state["pid"].as_u64()) {
                Some(pid) => {
                    let managed = owner.is_some_and(|state| state["serviceManaged"] == true);
                    let note = if managed {
                        ""
                    } else {
                        ", which the background service did not start,"
                    };
                    format!(
                        "Stop T3 Code server process {pid}{note} before repairing the database."
                    )
                }
                None => RepairError::InUse.to_string(),
            };
            Failure::error("DatabaseInUseError", message)
        }
        error => Failure::error("ServerOwnershipError", error),
    })
}

fn reclaim(config: &ServerConfig, status: &Status) -> Outcome {
    let database = config.db_path();
    let live = (status.database_bytes - status.reclaimable_bytes).max(0);
    if let Some(short) = offline::space_shortfall(&database, live) {
        return Err(Failure::error(
            "DatabaseInsufficientSpaceError",
            format!(
                "Reclaiming needs {} of free disk space in {}. {} is free.",
                bytes(short.needed_bytes),
                short.directory,
                bytes(short.free_bytes)
            ),
        ));
    }
    println!("\nReclaiming database space. Each step is shown as it starts.");
    let started = Instant::now();
    let host = Host::this();
    let done = service_of(config, &host).with_stopped(|| {
        let _lock = lock_home(config)?;
        offline::compact(&database, |step| {
            println!("  [{}] {step}", elapsed(started))
        })
        .map_err(|error| repair_failure(&error, "DatabaseCompactError"))
    })?;
    let events = done.pruned.events;
    println!(
        "Done in {}: {} -> {}, {events} superseded {} removed.",
        elapsed(started),
        bytes(done.before_bytes as f64),
        bytes(done.after_bytes as f64),
        if events == 1 { "event" } else { "events" }
    );
    Ok(())
}

pub fn run(args: &Args) -> Outcome {
    let (fix, dry_run) = (args.flag("fix"), args.flag("dry-run"));
    let config = home::config(args, true)?;
    let policy = managed_policy::load(&managed_policy::path())
        .map_err(|message| Failure::error("ManagedPolicyFileError", message))?;
    managed_policy::install(policy);
    if !dry_run {
        config
            .prepare_directories()
            .map_err(|error| Failure::error("PlatformError", error))?;
    }
    report_settings_file(&config.settings_path());
    let database = config.db_path();
    if !database.exists() {
        return Err(Failure::error(
            "DatabaseMissingError",
            "No existing T3 Code database was found in this data directory.",
        ));
    }
    let status = offline::inspect(&database).map_err(|_| {
        Failure::error(
            "DatabaseInspectError",
            "Could not read the database. Check that this user can open it.",
        )
    })?;
    let offers = report(&status);
    if offers.is_empty() {
        println!("Nothing to repair.");
        return Ok(());
    }
    for offer in &offers {
        println!("\n{}\n  {}", offer.title(), offer.description);
    }
    if dry_run {
        println!("\nDry run: nothing changed.");
        return Ok(());
    }
    let selected: Vec<Repair> = if fix {
        let recommended = offers.iter().filter(|offer| offer.recommended);
        recommended.map(|offer| offer.repair).collect()
    } else if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        let choices = offers.iter().map(|offer| Choice {
            title: offer.title(),
            description: None,
            selected: offer.recommended,
        });
        multi_select(
            "Choose repairs to run",
            &SelectWords::default(),
            choices.collect(),
        )
        .unwrap_or_default()
        .into_iter()
        .map(|index| offers[index].repair)
        .collect()
    } else {
        println!("\nRun in a terminal to choose repairs, or pass --fix for the recommended ones.");
        return Ok(());
    };
    if selected.is_empty() {
        println!(
            "{}",
            if fix {
                "No recommended repairs; nothing changed."
            } else {
                "No repairs selected; nothing changed."
            }
        );
        return Ok(());
    }
    if selected.contains(&Repair::Database) {
        reclaim(&config, &status)?;
    }
    if selected.contains(&Repair::Legacy) {
        offline::remove_legacy(&database)
            .map_err(|error| repair_failure(&error, "LegacyDatabaseRemoveError"))?;
        println!("\nDeleted the database from before 0.1.0.");
    }
    Ok(())
}
