//! `t3 feedback` (`cli/feedback.ts`): sends a report through the running server, or lists the
//! ones saved on this machine.

use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

use crate::feedback::{CLI_CLIENT_LABEL, Refused};

use super::parser::Args;
use super::tools::{line, with_tools};
use super::{Failure, Outcome, home};

const LIST_LIMIT: i64 = 50;

pub async fn submit(args: &Args) -> Outcome {
    let text = |name: &str| args.text(name).unwrap_or_default();
    let report = json!({
        "kind": text("kind"),
        "subject": text("subject"),
        "expected": text("expected"),
        "actual": text("actual"),
        "workaround": text("workaround"),
    });
    let sent = with_tools(args, CLI_CLIENT_LABEL, async |tools| {
        tools.call("t3_feedback", report, &["kind", "id"]).await
    })
    .await
    .map_err(|failure| match failure {
        // The server hides the feedback tools from every session while the setting is off.
        Failure::Line { message, .. }
            if message.starts_with("This T3 Code server has no t3_feedback tool") =>
        {
            line(Refused::Off.message())
        }
        failure => failure,
    })?;
    println!("{sent}");
    Ok(())
}

/// The latest reports, newest first, read without writing anything; a database from before agent
/// feedback has none.
fn reports(db: &std::path::Path) -> rusqlite::Result<Vec<Value>> {
    let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let present: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'agent_feedback'",
        [],
        |row| row.get(0),
    )?;
    if present == 0 {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT id, thread_id, created_at, kind, subject, expected, actual, workaround,
                user_requested, trace, source, sent
         FROM agent_feedback ORDER BY rowid DESC LIMIT ?1",
    )?;
    let keys = [
        "id",
        "threadId",
        "createdAt",
        "kind",
        "subject",
        "expected",
        "actual",
        "workaround",
        "userRequested",
        "trace",
        "source",
        "sent",
    ];
    let rows = statement.query_map([LIST_LIMIT], |row| {
        let mut report = Map::new();
        for (index, key) in keys.iter().enumerate() {
            let value = match *key {
                "userRequested" | "sent" => json!(row.get::<_, i64>(index)? == 1),
                "trace" => match row.get::<_, Option<String>>(index)? {
                    Some(text) => serde_json::from_str(&text).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            index,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?,
                    None => Value::Null,
                },
                _ => json!(row.get::<_, Option<String>>(index)?),
            };
            report.insert((*key).to_owned(), value);
        }
        Ok(Value::Object(report))
    })?;
    rows.collect()
}

pub fn list(args: &Args) -> Outcome {
    let config = home::config(args)?;
    // Settings first, from the file alone, so Off never opens the database.
    let settings = crate::server_config::read_settings(&config.settings_path());
    let mode = settings
        .get("agentFeedback")
        .and_then(|feedback| feedback["mode"].as_str());
    if mode.is_none_or(|mode| mode == "off") {
        return Err(line(Refused::Off.message()));
    }
    let db = config.db_path();
    let reports = if db.exists() {
        reports(&db).map_err(|_| {
            line(format!(
                "Could not read this machine's feedback reports: {}",
                Refused::Storage.message()
            ))
        })?
    } else {
        Vec::new()
    };
    if args.flag("json") {
        println!("{}", Value::Array(reports));
        return Ok(());
    }
    for report in reports {
        let text = |key: &str| report[key].as_str().unwrap_or_default();
        let or_dash = |text: &str| if text.is_empty() { "-" } else { text }.to_owned();
        let words = [
            text("createdAt").to_owned(),
            report["threadId"].as_str().unwrap_or("-").to_owned(),
            text("kind").to_owned(),
            or_dash(text("subject")),
            if report["userRequested"] == true {
                "approved"
            } else {
                "unprompted"
            }
            .to_owned(),
            if report["sent"] == true {
                "sent"
            } else {
                "local"
            }
            .to_owned(),
        ];
        println!("{}", words.join("  "));
        println!("  expected: {}", text("expected"));
        println!("  actual: {}", text("actual"));
        if !text("workaround").is_empty() {
            println!("  workaround: {}", text("workaround"));
        }
        let trace = &report["trace"];
        if trace.is_object() {
            let entries = trace["entries"].as_array().map_or(0, Vec::len);
            println!(
                "  trace: outline of {} {} ({entries} {}), text of {}",
                trace["turns"],
                if trace["turns"] == 1 { "turn" } else { "turns" },
                if entries == 1 { "entry" } else { "entries" },
                trace["textTurns"]
            );
        }
    }
    Ok(())
}
