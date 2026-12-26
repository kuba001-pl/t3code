//! Brings an older database to this version (`apps/server/src/persistence/Migrations.ts`). Both
//! servers keep one ledger, `effect_sql_migrations`, so either goes on where the other stopped.
//!
//! All of the 135 migrations are here, not only the recent ones: nearly all of each is SQL, which
//! `migrations.sql` holds as the Node server runs it, and the oldest are needed for the
//! `state.sqlite` of T3 Code before 0.1. Each runs in its own transaction together with its ledger
//! row, so an interrupted upgrade keeps what is finished and the next start goes on after it.

mod links;
mod projects;
mod settlements;
mod texts;

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, TransactionBehavior};

/// Every statement of every migration; see `scripts/dump-migrations.mjs`.
const MIGRATIONS: &str = include_str!("migrations.sql");
/// Earlier builds could have added these columns under another id.
const COLUMNS_MAY_EXIST: [i64; 28] = [
    17, 21, 22, 23, 27, 28, 32, 33, 34, 35, 36, 38, 39, 40, 41, 42, 43, 45, 47, 48, 49, 51, 54, 71,
    87, 90, 91, 104,
];
/// From here on a name in the ledger must be this version's.
const FIRST_V2: i64 = 55;
const LEDGER: &str = r#"CREATE TABLE IF NOT EXISTS "effect_sql_migrations" (
  migration_id integer PRIMARY KEY NOT NULL,
  created_at datetime NOT NULL DEFAULT current_timestamp,
  name VARCHAR(255) NOT NULL
)"#;
const SEARCH_INDEX: &str = "orchestration_v2_message_search";

/// `DatabaseMigrationProgress`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub current: usize,
    pub total: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum MigrationError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Migration \"{id}_{name}\" failed: {cause}")]
    Failed {
        id: i64,
        name: &'static str,
        cause: rusqlite::Error,
    },
    #[error(
        "This database's migration history would skip required schema migrations: {skipped}. The migrator skips every id up to the highest recorded id ({latest}), regardless of name. It was probably written by a different build. Start the build that wrote it, or report this migration history so an upgrade path can be added."
    )]
    WouldSkip { skipped: String, latest: i64 },
    #[error("Cannot upgrade V2 preview with unexpected later migrations.")]
    Preview,
}

struct Migration {
    id: i64,
    name: &'static str,
    body: &'static str,
}

fn migrations() -> impl Iterator<Item = Migration> {
    MIGRATIONS.split("--- ").skip(1).filter_map(|part| {
        let (title, body) = part.split_once('\n')?;
        let (id, name) = title.split_once(' ')?;
        Some(Migration {
            id: id.parse().ok()?,
            name,
            body,
        })
    })
}

fn failed(message: String) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(message.into())
}

/// The recorded ids and names, and `None` without a ledger.
fn recorded(connection: &Connection) -> rusqlite::Result<Option<HashMap<i64, String>>> {
    if !has(connection, "table", "effect_sql_migrations")? {
        return Ok(None);
    }
    connection
        .prepare("SELECT migration_id, name FROM effect_sql_migrations")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()
        .map(Some)
}

pub(super) fn has(connection: &Connection, kind: &str, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = ?1 AND name = ?2)",
        [kind, name],
        |row| row.get(0),
    )
}

fn latest(history: &HashMap<i64, String>) -> i64 {
    history.keys().copied().max().unwrap_or(0)
}

/// The id a preview of V2 gave its first migration, when one did.
fn preview(history: &HashMap<i64, String>) -> Result<Option<i64>, MigrationError> {
    let named = |id: i64, name: &str| history.get(&id).is_some_and(|found| found == name);
    let Some(id) = [53, 54]
        .into_iter()
        .find(|id| named(*id, "OrchestrationV2"))
    else {
        return Ok(None);
    };
    let known = |other: i64| {
        other == id
            || id == 54
                && (other == 53 && named(53, "PullRequestFilesViewed")
                    || other == 55 && named(55, "RemoveRedundantProjectionIndexes"))
    };
    let is_valid = history.keys().filter(|id| **id >= 53).all(|id| known(*id));
    is_valid.then_some(Some(id)).ok_or(MigrationError::Preview)
}

/// The history as [`reconcile_preview`] leaves it, and whether that has something to do.
fn reconciled(
    mut history: HashMap<i64, String>,
) -> Result<(HashMap<i64, String>, bool), MigrationError> {
    let Some(id) = preview(&history)? else {
        return Ok((history, false));
    };
    if history.remove(&55).is_some() {
        history.insert(56, "RemoveRedundantProjectionIndexes".into());
    }
    history.remove(&id);
    history.insert(53, "PullRequestFilesViewed".into());
    history.insert(54, "ProjectionThreadsAutoSettleDisabledAt".into());
    history.insert(55, "OrchestrationV2".into());
    Ok((history, true))
}

/// `skippedV2Migrations`.
fn skipped(history: &HashMap<i64, String>) -> Vec<String> {
    let latest = latest(history);
    migrations()
        .filter(|migration| (FIRST_V2..=latest).contains(&migration.id))
        .filter(|migration| history.get(&migration.id).map(String::as_str) != Some(migration.name))
        .map(|Migration { id, name, .. }| {
            let found = history.get(&id).map_or("nothing", String::as_str);
            format!("{id}_{name} (recorded: {found})")
        })
        .collect()
}

/// Whether [`run`] would change this database, or why it would refuse it. Only reads.
pub fn is_pending(connection: &Connection) -> Result<bool, MigrationError> {
    let Some(history) = recorded(connection)? else {
        return Ok(true);
    };
    let (history, is_preview) = reconciled(history)?;
    let skipped = skipped(&history);
    if !skipped.is_empty() {
        return Err(MigrationError::WouldSkip {
            skipped: skipped.join(", "),
            latest: latest(&history),
        });
    }
    Ok(is_preview || latest(&history) < super::MIGRATION_HEAD)
}

/// `runMigrations`. The lines it prints are the Node server's, which the desktop app reads to wait
/// for as long as they come. `report` hears of each migration as it starts.
pub fn run(
    connection: &mut Connection,
    report: &dyn Fn(Option<Progress>),
) -> Result<(), MigrationError> {
    let is_pending = is_pending(connection)?;
    if is_pending {
        println!("Running database migrations");
        reconcile_preview(connection)?;
    }
    let done = latest(&recorded(connection)?.unwrap_or_default());
    let pending: Vec<Migration> = migrations()
        .filter(|migration| migration.id > done)
        .collect();
    let total = pending.len();
    let result = (pending.iter().enumerate()).try_for_each(|(index, migration)| {
        let current = index + 1;
        report(Some(Progress { current, total }));
        if done > 0 {
            println!(
                "Upgrading database ({current} of {total}) migration={}_{}",
                migration.id, migration.name
            );
        }
        step(connection, migration)
    });
    report(None);
    result?;
    if is_pending {
        println!("Migrations ran successfully");
    }
    let known: HashMap<i64, &str> = migrations().map(|m| (m.id, m.name)).collect();
    let history = recorded(connection)?.unwrap_or_default();
    let mut other: Vec<_> = (history.iter())
        .filter(|(id, name)| known.get(id) != Some(&name.as_str()))
        .map(|(id, name)| match known.get(id) {
            Some(expected) => (id, format!("{id}:{name} (this build: {expected})")),
            None => (id, format!("{id}:{name} (unknown to this build)")),
        })
        .collect();
    if !other.is_empty() {
        other.sort();
        let other: Vec<String> = other.into_iter().map(|(_, text)| text).collect();
        eprintln!(
            "Database migration history diverges from this build; recorded migration ids are skipped, not reconciled by name. divergent={}",
            other.join(", ")
        );
    }
    Ok(())
}

fn step(connection: &mut Connection, migration: &Migration) -> Result<(), MigrationError> {
    connection.execute_batch(LEDGER)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let latest: Option<i64> = transaction.query_row(
        "SELECT MAX(migration_id) FROM effect_sql_migrations",
        [],
        |row| row.get(0),
    )?;
    if latest.is_some_and(|latest| latest >= migration.id) {
        // Another process ran it meanwhile.
        return Ok(());
    }
    transaction.execute(
        "INSERT INTO effect_sql_migrations (migration_id, name) VALUES (?1, ?2)",
        (migration.id, migration.name),
    )?;
    apply(&transaction, migration).map_err(|cause| MigrationError::Failed {
        id: migration.id,
        name: migration.name,
        cause,
    })?;
    transaction.commit()?;
    Ok(())
}

fn apply(connection: &Connection, migration: &Migration) -> rusqlite::Result<()> {
    let may_exist = COLUMNS_MAY_EXIST.contains(&migration.id);
    // The space at a statement's end is part of the text that SQLite keeps.
    let body = migration.body.trim_end_matches("\n\n");
    for statement in body.split("\n--;\n") {
        if may_exist && adds_known_column(connection, statement)? {
            continue;
        }
        // Migration 69 left the index out where SQLite could not make it.
        if migration.id > 69
            && statement.contains(SEARCH_INDEX)
            && !has(connection, "table", SEARCH_INDEX)?
        {
            continue;
        }
        connection.execute_batch(statement)?;
    }
    match migration.id {
        50 => links::fill_table(connection),
        55 => projects::record(connection),
        64 => links::canonicalize(connection),
        66 => settlements::repair(connection),
        81 => texts::fill_search_text(connection),
        133 => texts::strip_images(connection),
        134 => texts::refresh_link_labels(connection),
        _ => Ok(()),
    }
}

fn adds_known_column(connection: &Connection, statement: &str) -> rusqlite::Result<bool> {
    let mut words = statement.split_whitespace();
    let table = (words.next() == Some("ALTER") && words.next() == Some("TABLE"))
        .then(|| words.next())
        .flatten();
    let column = (words.next() == Some("ADD") && words.next() == Some("COLUMN"))
        .then(|| words.next())
        .flatten();
    let (Some(table), Some(column)) = (table, column) else {
        return Ok(false);
    };
    connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        [table, column],
        |row| row.get(0),
    )
}

/// `reconcileV2PreviewMigration`: previews gave V2 the ids 53 or 54, which are others' now.
fn reconcile_preview(connection: &mut Connection) -> Result<(), MigrationError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let history = recorded(&transaction)?.unwrap_or_default();
    let Some(id) = preview(&history)? else {
        return Ok(());
    };
    for migration in migrations().filter(|m| m.id == 53 && id == 53 || m.id == 54) {
        apply(&transaction, &migration)?;
    }
    transaction.execute_batch(
        "UPDATE effect_sql_migrations SET migration_id = 56
           WHERE migration_id = 55 AND name = 'RemoveRedundantProjectionIndexes'",
    )?;
    transaction.execute(
        "UPDATE effect_sql_migrations SET migration_id = 55
           WHERE migration_id = ?1 AND name = 'OrchestrationV2'",
        [id],
    )?;
    if id == 53 {
        transaction.execute_batch(
            "INSERT INTO effect_sql_migrations (migration_id, name)
               VALUES (53, 'PullRequestFilesViewed')",
        )?;
    }
    transaction.execute_batch(
        "INSERT INTO effect_sql_migrations (migration_id, name)
           VALUES (54, 'ProjectionThreadsAutoSettleDisabledAt')",
    )?;
    transaction.commit()?;
    Ok(())
}

/// Pages through `query`, which takes the last key and a page size, without holding a statement
/// open while the rows change.
fn pages<K, T>(
    connection: &Connection,
    query: &str,
    size: usize,
    first: K,
    row: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<(K, T)>,
    mut change: impl FnMut(&K, T) -> rusqlite::Result<()>,
) -> rusqlite::Result<()>
where
    K: rusqlite::ToSql,
{
    let mut after = first;
    loop {
        let rows: Vec<(K, T)> = connection
            .prepare_cached(query)?
            .query_map((&after, size as i64), &row)?
            .collect::<rusqlite::Result<_>>()?;
        let count = rows.len();
        for (key, value) in rows {
            change(&key, value)?;
            after = key;
        }
        if count < size {
            return Ok(());
        }
    }
}

/// Why this version must not run on the database, asked before an update (`runServicePreflight`).
/// Starting on it is less strict: ids it does not know are only named then.
pub fn refusal(path: &Path, version: &str) -> Option<String> {
    if !path.exists() {
        return None;
    }
    let read = || -> rusqlite::Result<HashMap<i64, String>> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.execute_batch("PRAGMA busy_timeout = 5000;")?;
        Ok(recorded(&connection)?.unwrap_or_default())
    };
    let Ok(history) = read() else {
        return Some(format!(
            "Could not read this database to confirm t3@{version} supports it."
        ));
    };
    let mut newer: Vec<_> = (history.iter())
        .filter(|(id, _)| **id > super::MIGRATION_HEAD)
        .collect();
    if !newer.is_empty() {
        newer.sort();
        let newer: Vec<String> = (newer.iter())
            .map(|(id, name)| format!("{id}_{name}"))
            .collect();
        return Some(format!(
            "This database has migrations that t3@{version} does not know: {}. A newer build wrote them, and running t3@{version} on this database is not safe. Stay on the newer release, or wait for a release that includes these migrations.",
            newer.join(", ")
        ));
    }
    let wrong = match reconciled(history) {
        Ok((history, _)) => skipped(&history).join(", "),
        Err(_) => "an unexpected V2 preview history".into(),
    };
    (!wrong.is_empty()).then(|| {
        format!(
            "This database has incompatible migration history: {wrong}. Start the build that wrote it, or report this migration history so an upgrade path can be added."
        )
    })
}
