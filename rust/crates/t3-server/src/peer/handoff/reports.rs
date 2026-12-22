//! What a moving thread says there: its conversation, and what its subagents, which stay here,
//! were asked and last reported.

use std::collections::HashMap;

use rusqlite::Connection;
use serde_json::{Value, json};

use super::pack::Extra;
use super::utf16_prefix;
use crate::orchestration::{parse_payload, sink::read_payload, str_field};
use crate::time;

const MAX_SUBAGENTS_CARRIED: usize = 500;
const MAX_REPORT_CHARS: usize = 8_000;
const MAX_REPORTS_CHARS: usize = 150_000;
const MAX_LISTING_CHARS: usize = 190_000;
/// `OrchestratorMcpThreadImportInput.messages`' limit.
const MAX_MESSAGES: usize = 2_000;
const MAX_MESSAGE_CHARS: usize = 200_000;
const MAX_CONVERSATION_BYTES: usize = 4 * 1024 * 1024;

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn json_bytes(value: &Value) -> usize {
    serde_json::to_string(value).map_or(0, |text| text.len())
}

pub struct Subagent {
    record: Value,
    child: Option<Value>,
    last: Option<String>,
}

impl Subagent {
    /// The checkout of its own that it worked in, and the branch there.
    pub fn checkout(&self) -> Option<(&str, Option<&str>)> {
        let child = self.child.as_ref()?;
        Some((
            str_field(child, "worktreePath")?,
            str_field(child, "branch"),
        ))
    }

    fn text(&self, key: &str) -> Option<&str> {
        str_field(&self.record, key)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }

    /// Its section of the report: in full, or as one line.
    fn section(&self, work: &HashMap<&str, &Extra>, full: bool) -> String {
        let title = str_field(&self.record, "title")
            .or_else(|| {
                self.child
                    .as_ref()
                    .and_then(|child| str_field(child, "title"))
            })
            .unwrap_or("Subagent");
        let heading = format!(
            "{} ({})",
            utf16_prefix(title, 200),
            str_field(&self.record, "status").unwrap_or_default()
        );
        let moved = self.checkout().and_then(|(path, _)| work.get(path));
        let where_now = moved.and_then(|extra| checkout_report(extra));
        let task = str_field(&self.record, "prompt").unwrap_or_default().trim();
        let said = self
            .text("result")
            .or(self.last.as_deref().filter(|last| !last.is_empty()))
            .or(self.text("progress"))
            .unwrap_or("It reported nothing.");
        if full {
            let mut parts = vec![
                format!("## {heading}"),
                format!("Task: {}", utf16_prefix(task, 2_000)),
            ];
            parts.extend(where_now);
            parts.push(utf16_prefix(said, MAX_REPORT_CHARS).to_owned());
            return parts.join("\n\n");
        }
        let mut parts = vec![
            format!("- {heading}"),
            format!("Task: {}", utf16_prefix(task, 100)),
            format!("Report: {}", utf16_prefix(said, 160)),
        ];
        parts.extend(where_now);
        one_spaced(&parts.join(" "))
    }
}

/// `replace(/\s+/g, " ")`.
fn one_spaced(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut spaced = false;
    for character in text.chars() {
        if character.is_whitespace() {
            if !spaced {
                out.push(' ');
            }
            spaced = true;
        } else {
            out.push(character);
            spaced = false;
        }
    }
    out
}

/// `subagentsOf`: the thread's newest subagents, oldest first, and how many earlier ones it had.
pub fn subagents(
    connection: &Connection,
    thread_id: &str,
) -> rusqlite::Result<(Vec<Subagent>, usize)> {
    let mut statement = connection.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_subagents
         WHERE thread_id = ?1 ORDER BY COALESCE(started_at, ''), subagent_id",
    )?;
    let records = statement
        .query_map([thread_id], |row| row.get::<_, String>(0))?
        .map(|text| parse_payload(&text?))
        .collect::<rusqlite::Result<Vec<Value>>>()?;
    let unlisted = records.len().saturating_sub(MAX_SUBAGENTS_CARRIED);
    let mut last_said = connection.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id = ?1 AND role = 'assistant'
         ORDER BY created_at DESC, message_id DESC LIMIT 1",
    )?;
    let mut listed = Vec::new();
    for record in records.into_iter().skip(unlisted) {
        let (mut child, mut last) = (None, None);
        if let Some(child_id) = str_field(&record, "childThreadId") {
            child = read_payload(
                connection,
                "orchestration_v2_projection_threads",
                "thread_id",
                child_id,
            )?;
            let reported = str_field(&record, "result").is_some_and(|text| !text.trim().is_empty());
            if child.is_some()
                && !reported
                && let Some(row) = last_said.query([child_id])?.next()?
            {
                let message = parse_payload(&row.get::<_, String>(0)?)?;
                let text = str_field(&message, "text").unwrap_or_default().trim();
                last = Some(utf16_prefix(text, MAX_REPORT_CHARS).to_owned());
            }
        }
        listed.push(Subagent {
            record,
            child,
            last,
        });
    }
    Ok((listed, unlisted))
}

fn checkout_report(moved: &Extra) -> Option<String> {
    if let Some(commit) = &moved.pushed_commit {
        return Some(format!("Its work is on the remote at commit {commit}."));
    }
    if let Some(left) = &moved.left {
        return Some(format!(
            "The work in its own checkout stayed on that machine. {left}"
        ));
    }
    moved.commit.as_ref()?;
    let here = format!(
        "The work from its own checkout is here as the branch {}",
        moved.branch
    );
    Some(if moved.separate_index {
        format!(
            "{here}. Its last commit holds the working tree and its parent holds the staged version."
        )
    } else if moved.uncommitted {
        format!("{here}, whose last commit holds what was uncommitted when the thread moved.")
    } else {
        format!("{here}.")
    })
}

/// History selection keeps or drops whole messages. The branch inventory stays newest, and long
/// reports split on report boundaries, so they cannot crowd out every other one.
fn report_messages(summary: String, sections: Vec<String>) -> Vec<String> {
    let mut bytes = json_bytes(&json!(summary));
    let mut reports = vec![summary];
    for section in sections {
        let size = json_bytes(&json!(section)) + 4;
        match reports.last_mut() {
            Some(report) if bytes + size <= 12_000 => {
                report.push_str("\n\n");
                report.push_str(&section);
                bytes += size;
            }
            _ => {
                reports.push(section);
                bytes = size;
            }
        }
    }
    reports
}

/// `subagentReports`: what they were asked and said, and where the work from their own checkouts
/// is now. The agent that continues there cannot ask this machine for them.
pub fn subagent_reports(listed: &[Subagent], unlisted: usize, extras: &[Extra]) -> Vec<String> {
    if listed.is_empty() && extras.is_empty() {
        return Vec::new();
    }
    let work: HashMap<&str, &Extra> = extras
        .iter()
        .filter_map(|extra| Some((extra.cwd.as_deref()?, extra)))
        .collect();
    let mut used = 0;
    let mut listing = 0;
    let mut unfit = 0;
    let mut sections = Vec::new();
    // Newest first: when there are too many to carry in full, the older ones keep one line.
    for subagent in listed.iter().rev() {
        let section = subagent.section(&work, used < MAX_REPORTS_CHARS);
        let length = units(&section);
        if listing + length > MAX_LISTING_CHARS {
            unfit += 1;
            continue;
        }
        used += length;
        listing += length + 2;
        sections.push(section);
    }
    let branches: Vec<String> = extras
        .iter()
        .filter(|extra| extra.commit.is_some())
        .map(|extra| {
            let lfs = if extra.lfs { " (Git LFS pointers)" } else { "" };
            format!("{}{lfs}", extra.branch)
        })
        .collect();
    let missing: Vec<String> = extras
        .iter()
        .filter(|extra| extra.cwd.is_none())
        .filter_map(|extra| {
            let left = extra.left.as_ref()?;
            Some(format!("{} stayed behind. {left}", extra.branch))
        })
        .collect();
    let names = branches.join(", ");
    let too_long = units(&names) > 4_000;
    let mut summary = vec![
        "Subagents this thread started before it moved stayed on the source machine. Their reports are in the imported conversation.".to_owned(),
    ];
    if too_long {
        summary.push(format!(
            "This move carried {} branches. List them with git branch --list 't3code/moved/*'.",
            branches.len()
        ));
    } else if !names.is_empty() {
        summary.push(format!("Branches carried by this move: {names}."));
    }
    if !missing.is_empty() {
        summary.push(format!(
            "{} previously carried branches did not move this time.",
            missing.len()
        ));
    }
    if unlisted + unfit > 0 {
        summary.push(format!(
            "{} earlier subagents are not listed.",
            unlisted + unfit
        ));
    }
    sections.extend(missing);
    if too_long {
        sections.extend(branches.iter().map(|branch| format!("- {branch}")));
    }
    report_messages(summary.join("\n\n"), sections)
}

/// The newest messages that fit one import, oldest first, then the reports.
pub fn conversation(
    connection: &Connection,
    thread_id: &str,
    reports: Vec<String>,
) -> rusqlite::Result<Vec<Value>> {
    let now = time::now_iso();
    let mut messages: Vec<Value> = reports
        .into_iter()
        .map(|text| json!({"role": "assistant", "text": text, "createdAt": now}))
        .collect();
    let mut bytes: usize = messages.iter().map(|message| json_bytes(message) + 1).sum();
    let mut statement = connection.prepare(
        "SELECT payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id = ?1 AND role IN ('user', 'assistant')
         ORDER BY created_at DESC, message_id DESC LIMIT ?2",
    )?;
    let mut rows = statement.query(rusqlite::params![thread_id, MAX_MESSAGES as i64])?;
    while let Some(row) = rows.next()? {
        if messages.len() == MAX_MESSAGES {
            break;
        }
        let message = parse_payload(&row.get::<_, String>(0)?)?;
        let text = str_field(&message, "text").unwrap_or_default();
        if message["streaming"] == true
            || message.get("notification").is_some()
            || message.get("delegatedCompletion").is_some()
            || text.trim().is_empty()
        {
            continue;
        }
        let imported = json!({
            "role": if message["role"] == "user" { "user" } else { "assistant" },
            "text": utf16_prefix(text, MAX_MESSAGE_CHARS),
            "createdAt": time::normalize_iso(str_field(&message, "createdAt").unwrap_or_default()),
        });
        bytes += json_bytes(&imported) + 1;
        if bytes > MAX_CONVERSATION_BYTES {
            break;
        }
        messages.push(imported);
    }
    messages.reverse();
    Ok(messages)
}
