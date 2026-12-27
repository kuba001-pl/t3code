//! What a thread's MCP apps told the model (`McpAppModelContext.ts`), sent with the next prompt or
//! steer as quoted user input: an app writes it, so it is never an instruction.

use std::collections::{BTreeMap, HashMap};

use base64::Engine as _;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::Providers;

pub(crate) struct Note {
    pub(crate) key: String,
    pub(crate) text: String,
    updated_at: String,
}

impl Note {
    fn quoted(&self) -> String {
        let Self {
            key,
            text,
            updated_at,
        } = self;
        format!("<external_{key} updated_at=\"{updated_at}\">{text}</external_{key}>")
    }
}

type Held = BTreeMap<String, String>;

/// The notes an ACP agent holds. A prompt offers the ones it lacks; they count as delivered once
/// the agent took the prompt.
#[derive(Default)]
pub(crate) struct Ledger {
    delivered: Held,
    /// `delivered` and what the running turn's prompts carry, by the offer that set it.
    offered: Option<(u64, Held)>,
    /// The offer each note was last delivered with.
    committed: HashMap<String, u64>,
    offers: u64,
    compactions: u64,
}

/// The notes one prompt carries.
pub(crate) struct Offer {
    notes: Vec<Note>,
    before: Option<(u64, Held)>,
    number: u64,
    compactions: u64,
}

impl Ledger {
    pub(crate) fn begin_turn(&mut self) {
        self.offered = None;
        self.committed.clear();
    }

    /// The agent lost its conversation, or the part with the notes.
    pub(crate) fn forget(&mut self) {
        self.begin_turn();
        self.delivered.clear();
        self.compactions += 1;
    }

    pub(crate) fn offer(&mut self, notes: Vec<Note>, is_command: bool) -> Option<Offer> {
        let before = self.offered.clone();
        let mut held = match &before {
            Some((_, held)) => held.clone(),
            None => self.delivered.clone(),
        };
        let mut notes = notes;
        notes.retain(|note| held.get(&note.key) != Some(&note.text));
        if is_command || notes.is_empty() {
            return None;
        }
        let texts = notes
            .iter()
            .map(|note| (note.key.clone(), note.text.clone()));
        held.extend(texts);
        self.offers += 1;
        self.offered = Some((self.offers, held));
        Some(Offer {
            notes,
            before,
            number: self.offers,
            compactions: self.compactions,
        })
    }

    pub(crate) fn deliver(&mut self, offer: Offer) {
        if offer.compactions != self.compactions {
            return;
        }
        for note in offer.notes {
            let last = self.committed.entry(note.key.clone()).or_default();
            if *last < offer.number {
                *last = offer.number;
                self.delivered.insert(note.key, note.text);
            }
        }
    }

    /// The agent dropped the prompt, so the next one carries its notes again.
    pub(crate) fn take_back(&mut self, offer: Offer) {
        if self
            .offered
            .as_ref()
            .is_some_and(|(number, _)| *number == offer.number)
        {
            self.offered = offer.before;
        }
    }
}

impl Offer {
    pub(crate) fn blocks(&self) -> impl Iterator<Item = Value> + '_ {
        let notes = self.notes.iter();
        notes.map(|note| json!({"type": "text", "text": note.quoted()}))
    }

    /// The notes before `text`, for an agent whose steers are plain text.
    pub(crate) fn before_text(&self, text: &str) -> String {
        let notes: Vec<String> = self.notes.iter().map(Note::quoted).collect();
        let notes = notes.join("\n");
        if text.is_empty() {
            notes
        } else {
            format!("{notes}\n\n{text}")
        }
    }
}

/// `McpAppModelContext.forProvider`: a failed read sends none.
pub(crate) async fn of_thread(providers: &Providers, thread_id: &str) -> Vec<Note> {
    let thread_id = thread_id.to_owned();
    let read = providers
        .engine()
        .read(move |connection| notes(connection, &thread_id))
        .await;
    read.unwrap_or_else(|error| {
        eprintln!("mcp app model context not read: {error}");
        Vec::new()
    })
}

/// `forThread`. A fork keeps the notes of runs its source rolls back later; a started `/clear`
/// that no scheduled task sent drops the older ones.
fn notes(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<Note>> {
    let mut statement = connection.prepare_cached(
        "WITH boundary AS (
           SELECT COALESCE(MAX(b.ordinal), 0) AS min_ordinal
           FROM orchestration_v2_projection_runs AS b
           WHERE b.thread_id = ?1
             AND json_extract(b.payload_json, '$.freshContext') = 1
             AND b.status <> 'queued'
             AND NOT (
               b.status = 'cancelled'
               AND json_extract(b.payload_json, '$.startedAt') IS NULL
               AND json_extract(b.payload_json, '$.restartContinuationOfRunId') IS NULL
             )
             AND (
               CASE
                 WHEN EXISTS (
                   SELECT 1 FROM orchestration_v2_projection_turn_items AS own
                   WHERE own.thread_id = b.thread_id AND own.type = 'user_message'
                     AND own.run_id = b.run_id
                 )
                 THEN (
                   SELECT json_extract(ti.payload_json, '$.scheduledTaskId')
                   FROM orchestration_v2_projection_turn_items AS ti
                   WHERE ti.thread_id = b.thread_id AND ti.type = 'user_message'
                     AND ti.run_id = b.run_id
                   ORDER BY ti.ordinal LIMIT 1
                 )
                 ELSE (
                   SELECT json_extract(ti.payload_json, '$.scheduledTaskId')
                   FROM orchestration_v2_projection_turn_items AS ti
                   WHERE ti.thread_id = b.thread_id AND ti.type = 'user_message'
                     AND json_extract(ti.payload_json, '$.messageId')
                       = json_extract(b.payload_json, '$.userMessageId')
                   ORDER BY ti.ordinal LIMIT 1
                 )
               END
             ) IS NULL
         )
         SELECT context.item_id, context.text, context.updated_at
         FROM mcp_app_model_context AS context
         CROSS JOIN boundary
         JOIN orchestration_v2_projection_turn_items AS item
           ON item.turn_item_id = context.item_id
         LEFT JOIN orchestration_v2_projection_runs AS run ON run.run_id = item.run_id
         WHERE context.thread_id = ?1
           AND (
             run.status IS NULL
             OR run.status <> 'rolled_back'
             OR run.thread_id <> context.thread_id
           )
           AND (
             boundary.min_ordinal = 0
             OR (run.thread_id = context.thread_id AND run.ordinal >= boundary.min_ordinal)
           )
         ORDER BY context.updated_at, context.item_id",
    )?;
    let rows = statement.query_map([thread_id], |row| {
        let item: String = row.get(0)?;
        Ok(Note {
            key: format!("mcp_app_{}", key_part(&item)),
            text: row.get(1)?,
            updated_at: row.get(2)?,
        })
    })?;
    rows.collect()
}

/// The item id alone is unique and needs no escaping; server and tool names are free text.
fn key_part(item: &str) -> String {
    item.encode_utf16()
        .map(|unit| match char::from_u32(u32::from(unit)) {
            Some(c) if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') => c,
            _ => '_',
        })
        .collect()
}

/// `claudeAppContextDigests`, by key.
pub(crate) fn digests(notes: &[Note]) -> Value {
    let digest = |note: &Note| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(&note.text))
    };
    let digests: Map<String, Value> = notes
        .iter()
        .map(|note| (note.key.clone(), json!(digest(note))))
        .collect();
    Value::Object(digests)
}

/// The notes `sent` lacks as Codex context entries, by key.
pub(crate) fn untrusted(notes: &[Note], sent: &Value) -> Map<String, Value> {
    notes
        .iter()
        .filter(|note| sent[&note.key]["value"] != note.text.as_str())
        .map(|note| {
            let entry = json!({"kind": "untrusted", "value": note.text});
            (note.key.clone(), entry)
        })
        .collect()
}

/// `withClaudeAppContext`: the notes `seen` lacks go before the prompt. A slash command runs only
/// when it opens a plain prompt, so its notes wait for the next turn. `None` when nothing is sent,
/// else the bytes the notes add.
pub(crate) fn add(content: &mut Value, notes: &[Note], seen: &Value) -> Option<i64> {
    let sent = digests(notes);
    let blocks: Vec<Value> = notes
        .iter()
        .filter(|note| seen[&note.key] != sent[&note.key])
        .map(|note| json!({"type": "text", "text": note.quoted()}))
        .collect();
    let command = content.as_str().is_some_and(|text| text.starts_with('/'));
    if blocks.is_empty() || command {
        return None;
    }
    let mut blocks = Value::Array(blocks);
    let bytes = i64::try_from(blocks.to_string().len()).unwrap_or(i64::MAX);
    if let Some(blocks) = blocks.as_array_mut() {
        match content.take() {
            Value::Array(rest) => blocks.extend(rest),
            text => blocks.push(json!({"type": "text", "text": text})),
        }
    }
    *content = blocks;
    Some(bytes)
}
