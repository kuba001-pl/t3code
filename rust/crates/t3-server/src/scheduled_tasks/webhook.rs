//! Webhook deliveries of scheduled tasks: `triggerWebhook`, the coalescing windows it leaves for
//! `dispatchPending`, and the relay's delivery proof (`webhookDedupe.ts`,
//! `webhookVerification.ts`, `RelayDeliveryProof.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use hmac::{Hmac, Mac as _};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use super::webhook_template::{self as template, Rendered, WebhookRequest};
use super::{
    COLUMNS, DUE_HINT_MAX_AGE_MS, DueHint, TaskError, TaskResult, Trigger, locked, read_row,
    run_task_for, service, write,
};
use crate::SharedState;
use crate::host::managed_policy;
use crate::host::telemetry::js_trim;
use crate::orchestration::str_field;
use crate::time::{format_iso, now_ms};

const PROMPT_TOO_LONG: &str = "The filled-in prompt is too long.";
const MAX_PROMPT_CHARS: usize = 120_000;
const DELIVERY_RETENTION: i64 = 50;
const SUPPRESSED_RETENTION: i64 = 20;
const SUPPRESSED_LOG_PER_MINUTE: usize = 10;
const LOG_BODY_LIMIT: usize = 64 * 1024;
const LOG_PROMPT_LIMIT: usize = 64 * 1024;
const MAX_QUEUED_PER_TASK: i64 = 20;
const RATE_LIMIT_PER_MINUTE: usize = 60;
const MINUTE: i64 = 60_000;
const REPLAY_KEPT_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const RELAY_CLAIM_KEPT_MS: i64 = 48 * 60 * 60 * 1000;
/// Covers the relay's 24-hour hold plus a margin.
const MAX_PROOF_AGE_S: f64 = 25.0 * 60.0 * 60.0;
const CLOCK_TOLERANCE_S: f64 = 60.0;

/// One request to a task's URL.
pub struct Delivery {
    pub hook_id: String,
    pub token: String,
    pub request: WebhookRequest,
    pub body: Vec<u8>,
    /// Set only when the relay's proof verified.
    pub relay: Option<RelayDelivery>,
}

#[derive(Debug, Clone)]
pub struct RelayDelivery {
    pub id: String,
    pub received_at: String,
}

/// `WebhookTriggerResult`: the HTTP status, body and outcome header.
pub struct Answer {
    pub status: u16,
    pub body: Value,
    pub outcome: &'static str,
}

impl Answer {
    fn error(status: u16, error: &str, outcome: &'static str) -> Self {
        Self {
            status,
            body: json!({"error": error}),
            outcome,
        }
    }

    fn accepted(delivery_id: &str, outcome: &'static str) -> Self {
        Self {
            status: 202,
            body: json!({"deliveryId": delivery_id}),
            outcome,
        }
    }
}

#[derive(Default)]
struct RateWindow {
    /// Time and reservation id of each accepted entry.
    accepted: Vec<(i64, u64)>,
    rejected_logged: bool,
}

/// What webhook deliveries keep in memory, per task.
#[derive(Default)]
pub struct WebhookState {
    permits: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
    /// Immediate deliveries waiting for or holding their permit, per task and creation.
    queued: Mutex<HashMap<String, i64>>,
    rate: Mutex<HashMap<String, RateWindow>>,
    rejected_rate: Mutex<HashMap<String, RateWindow>>,
    dedupe_log: Mutex<HashMap<String, Vec<i64>>>,
    filtered_log: Mutex<HashMap<String, Vec<i64>>>,
    pending: Mutex<DueHint>,
    in_flight: Mutex<HashSet<String>>,
    reservations: AtomicU64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Allowed,
    FirstRejected,
    Rejected,
}

impl WebhookState {
    /// `forgetWebhookTask`.
    pub fn forget(&self, id: &str) {
        locked(&self.rate).remove(id);
        locked(&self.rejected_rate).remove(id);
        locked(&self.dedupe_log).remove(id);
        locked(&self.filtered_log).remove(id);
        locked(&self.permits).remove(id);
    }

    fn permit(&self, id: &str) -> Arc<tokio::sync::Semaphore> {
        locked(&self.permits)
            .entry(id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
            .clone()
    }

    /// `takeRateSlot`: a sliding one-minute window.
    fn take_rate(
        windows: &Mutex<HashMap<String, RateWindow>>,
        id: &str,
        now: i64,
        reservation: u64,
    ) -> Slot {
        let mut windows = locked(windows);
        let window = windows.entry(id.to_owned()).or_default();
        window.accepted.retain(|(at, _)| now - at < MINUTE);
        if window.accepted.len() >= RATE_LIMIT_PER_MINUTE {
            let first = !window.rejected_logged;
            window.rejected_logged = true;
            return if first {
                Slot::FirstRejected
            } else {
                Slot::Rejected
            };
        }
        window.accepted.push((now, reservation));
        window.rejected_logged = false;
        Slot::Allowed
    }

    fn reservation(&self) -> u64 {
        self.reservations.fetch_add(1, Ordering::Relaxed)
    }

    fn take_log(logs: &Mutex<HashMap<String, Vec<i64>>>, id: &str, now: i64) -> bool {
        let mut logs = locked(logs);
        let recent = logs.entry(id.to_owned()).or_default();
        recent.retain(|at| now - at < MINUTE);
        if recent.len() >= SUPPRESSED_LOG_PER_MINUTE {
            return false;
        }
        recent.push(now);
        true
    }

    fn invalidate_pending(&self) {
        let mut hint = locked(&self.pending);
        hint.version += 1;
        hint.hint = None;
    }
}

fn webhooks(state: &SharedState) -> &WebhookState {
    &service(state).webhooks
}

/// `constantTimeEquals`: compares hashes, so neither length leaks.
fn constant_time_equals(a: &str, b: &str) -> bool {
    Sha256::digest(a)
        .iter()
        .zip(Sha256::digest(b))
        .fold(0u8, |diff, (left, right)| diff | (left ^ right))
        == 0
}

/// `verifyWebhookSignature`: HMAC-SHA256 over the exact body bytes.
fn verify_signature(
    signature: &Value,
    secret: &str,
    headers: &Map<String, Value>,
    body: &[u8],
) -> bool {
    let header = str_field(signature, "header")
        .unwrap_or_default()
        .to_lowercase();
    let Some(received) = headers.get(&header).and_then(Value::as_str) else {
        return false;
    };
    let value = js_trim(received);
    let prefix = str_field(signature, "prefix").unwrap_or_default();
    if !value.to_lowercase().starts_with(&prefix.to_lowercase()) {
        return false;
    }
    let Some(candidate) = value.get(prefix.len()..) else {
        return false;
    };
    let tag = if signature["encoding"] == "hex" {
        decode_hex(candidate)
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(candidate.replace(['\r', '\n'], ""))
            .ok()
    };
    let (Some(tag), Ok(mut mac)) = (tag, Hmac::<Sha256>::new_from_slice(secret.as_bytes())) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&tag).is_ok()
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

fn random_hex() -> TaskResult<String> {
    let mut bytes = [0u8; 6];
    getrandom::fill(&mut bytes)
        .map_err(|_| TaskError::new("Could not generate frame id.", None))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// `loggedWebhookPrompt`: at most 64 Ki UTF-16 units, never half a character.
fn logged_prompt(prompt: &str) -> String {
    let mut units = 0;
    for (at, c) in prompt.char_indices() {
        units += c.len_utf16();
        if units > LOG_PROMPT_LIMIT {
            return prompt[..at].to_owned();
        }
    }
    prompt.to_owned()
}

fn too_long(prompt: &str) -> bool {
    js_trim(prompt).encode_utf16().count() > MAX_PROMPT_CHARS
}

/// `deliveryRequestBody`: a cut body drops the character the limit split.
fn logged_body(delivery: &Delivery) -> (String, bool) {
    if delivery.body.len() <= LOG_BODY_LIMIT {
        return (delivery.request.body_text.clone(), false);
    }
    let bytes = &delivery.body[..LOG_BODY_LIMIT];
    let mut decoder = encoding_rs::UTF_8.new_decoder_with_bom_removal();
    let mut out = String::with_capacity(
        decoder
            .max_utf8_buffer_length(bytes.len())
            .unwrap_or(LOG_BODY_LIMIT * 3),
    );
    let _ = decoder.decode_to_string(bytes, &mut out, false);
    (out, true)
}

/// The dedupe key a template renders to; empty when a value is missing.
fn dedupe_key(key: Option<&str>, request: &WebhookRequest) -> String {
    let Some(key) = key else {
        return String::new();
    };
    let rendered = template::render(key, request, "", true);
    if !rendered.missing.is_empty() || rendered.prompt.is_empty() {
        return String::new();
    }
    Sha256::digest(rendered.prompt)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn has_replay_key(c: &Connection, task: &str, key: &str, now: i64) -> rusqlite::Result<bool> {
    if key.is_empty() {
        return Ok(false);
    }
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM scheduled_task_webhook_replay_keys
         WHERE task_id = ?1 AND replay_key = ?2 AND expires_at > ?3)",
        params![task, key, now],
        |row| row.get(0),
    )
}

fn claim_replay_key(
    c: &Connection,
    task: &str,
    key: &str,
    delivery: &str,
    now: i64,
) -> rusqlite::Result<()> {
    if key.is_empty() {
        return Ok(());
    }
    c.execute(
        "DELETE FROM scheduled_task_webhook_replay_keys WHERE expires_at <= ?1",
        [now],
    )?;
    c.execute(
        "INSERT INTO scheduled_task_webhook_replay_keys (task_id, replay_key, delivery_id, expires_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![task, key, delivery, now + REPLAY_KEPT_MS],
    )?;
    Ok(())
}

fn release_replay(c: &Connection, delivery: &str) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM scheduled_task_webhook_replay_keys WHERE delivery_id = ?1",
        [delivery],
    )
    .map(|_| ())
}

/// `releaseFailedDelivery`: a delivery that never ran may be sent again.
fn release_failed(c: &Connection, delivery: &str) -> rusqlite::Result<()> {
    release_replay(c, delivery)?;
    c.execute(
        "DELETE FROM scheduled_task_webhook_relay_deliveries WHERE relay_delivery_id IN (
           SELECT substr(value, ?1) FROM scheduled_task_webhook_pending, json_each(delivery_ids_json)
           WHERE delivery_id = ?2 AND value LIKE 'delivery:relay:%')",
        params!["delivery:relay:".len() as i64 + 1, delivery],
    )?;
    if let Some(relay) = delivery.strip_prefix("delivery:relay:") {
        c.execute(
            "DELETE FROM scheduled_task_webhook_relay_deliveries WHERE relay_delivery_id = ?1",
            [relay],
        )?;
    }
    Ok(())
}

/// Each suppression bucket keeps its own rows, never real run history.
fn prune(c: &Connection, task: &str, outcome: &str, error: Option<&str>) -> rusqlite::Result<()> {
    const BUCKET: &str = "CASE WHEN outcome = 'filtered' THEN 'filtered'
        WHEN outcome IN ('duplicate', 'coalesced', 'rate_limited')
          OR error = 'The filled-in prompt is too long.' THEN 'dedupe'
        ELSE 'main' END";
    let (bucket, kept) = if outcome == "filtered" {
        ("filtered", SUPPRESSED_RETENTION)
    } else if matches!(outcome, "duplicate" | "coalesced" | "rate_limited")
        || error == Some(PROMPT_TOO_LONG)
    {
        ("dedupe", SUPPRESSED_RETENTION)
    } else {
        ("main", DELIVERY_RETENTION)
    };
    c.execute(
        &format!(
            "DELETE FROM scheduled_task_webhook_deliveries
             WHERE task_id = ?1 AND {BUCKET} = ?2 AND delivery_id NOT IN (
               SELECT delivery_id FROM scheduled_task_webhook_deliveries
               WHERE task_id = ?1 AND {BUCKET} = ?2
               ORDER BY received_at DESC, rowid DESC LIMIT ?3)"
        ),
        params![task, bucket, kept],
    )
    .map(|_| ())
}

/// A row of the delivery log, whatever its outcome.
#[derive(Clone)]
struct LogEntry {
    id: String,
    task_id: String,
    received_at: String,
    method: String,
    query: String,
    headers: String,
    body: String,
    body_bytes: i64,
    truncated: bool,
}

impl LogEntry {
    fn new(id: &str, task_id: &str, received_at: i64, delivery: &Delivery) -> Self {
        let (body, truncated) = logged_body(delivery);
        Self {
            id: id.to_owned(),
            task_id: task_id.to_owned(),
            received_at: format_iso(received_at),
            method: delivery.request.method.clone(),
            query: template::redact_query(&delivery.request.query),
            headers: Value::Object(template::redact_headers(&delivery.request.headers)).to_string(),
            body,
            body_bytes: delivery.body.len() as i64,
            truncated,
        }
    }

    /// `recordDelivery`.
    fn record(
        &self,
        c: &Connection,
        outcome: &str,
        verified: bool,
        rendered: Option<&Rendered>,
        error: Option<&str>,
    ) -> rusqlite::Result<()> {
        c.execute(
            "INSERT INTO scheduled_task_webhook_deliveries (
               delivery_id, task_id, received_at, method, query, headers_json, body, body_bytes,
               body_truncated, outcome, signature_verified, missing_fields_json, rendered_prompt,
               error)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
             WHERE EXISTS (SELECT 1 FROM scheduled_tasks WHERE task_id = ?2)
             ON CONFLICT (delivery_id) DO UPDATE SET
               outcome = excluded.outcome, signature_verified = excluded.signature_verified,
               missing_fields_json = excluded.missing_fields_json,
               rendered_prompt = excluded.rendered_prompt, error = excluded.error",
            params![
                self.id,
                self.task_id,
                self.received_at,
                self.method,
                self.query,
                self.headers,
                self.body,
                self.body_bytes,
                i64::from(self.truncated),
                outcome,
                i64::from(verified),
                json!(rendered.map(|r| r.missing.clone()).unwrap_or_default()).to_string(),
                rendered.map(|r| logged_prompt(&r.prompt)),
                error,
            ],
        )?;
        prune(c, &self.task_id, outcome, error)
    }

    /// `replaceDeliveryRequest`: the window's row shows the request it will run with.
    fn replace(&self, c: &Connection, owner: &str) -> rusqlite::Result<()> {
        c.execute(
            "UPDATE scheduled_task_webhook_deliveries SET method = ?1, query = ?2,
               headers_json = ?3, body = ?4, body_bytes = ?5, body_truncated = ?6
             WHERE delivery_id = ?7",
            params![
                self.method,
                self.query,
                self.headers,
                self.body,
                self.body_bytes,
                i64::from(self.truncated),
                owner
            ],
        )
        .map(|_| ())
    }
}

/// `markDeliveryFailed`.
fn mark_failed(c: &Connection, delivery: &str, message: &str) -> rusqlite::Result<()> {
    let task: Option<String> = c
        .query_row(
            "UPDATE scheduled_task_webhook_deliveries
             SET outcome = 'dispatch_failed', error = ?1 WHERE delivery_id = ?2 RETURNING task_id",
            params![message, delivery],
            |row| row.get(0),
        )
        .optional()?;
    match task {
        Some(task) => prune(c, &task, "dispatch_failed", Some(message)),
        None => Ok(()),
    }
}

/// How the database admitted a delivery.
enum Admission {
    Run,
    Pending,
    Coalesced,
    Duplicate,
    Refused { queue_full: bool, log: bool },
}

const DEDUPE_ERROR: &str = "Could not persist webhook dedupe state.";
const RECORD_ERROR: &str = "Could not record webhook delivery.";

/// `checkCapacity`: windows and immediate runs one task may hold.
fn queue_full(
    state: &SharedState,
    c: &Connection,
    task: &str,
    key: &str,
) -> rusqlite::Result<bool> {
    let pending: i64 = c.query_row(
        "SELECT COUNT(*) FROM scheduled_task_webhook_pending
         WHERE task_id = ?1 AND state IN ('pending', 'dispatching', 'running')",
        [task],
        |row| row.get(0),
    )?;
    let queued = locked(&webhooks(state).queued)
        .get(key)
        .copied()
        .unwrap_or(0);
    Ok(pending + queued >= MAX_QUEUED_PER_TASK)
}

/// Takes the task's run slot, or says how the refusal is reported.
fn reserve_run(state: &SharedState, task: &str, now: i64) -> Option<Admission> {
    let hooks = webhooks(state);
    match WebhookState::take_rate(&hooks.rate, task, now, hooks.reservation()) {
        Slot::Allowed => None,
        slot => Some(Admission::Refused {
            queue_full: false,
            log: slot == Slot::FirstRejected,
        }),
    }
}

/// Everything about one validated delivery the database steps need.
struct Admit {
    state: SharedState,
    task: Value,
    task_id: String,
    queue_key: String,
    delivery_id: String,
    request: WebhookRequest,
    entry: LogEntry,
    verified: bool,
    now: i64,
}

impl Admit {
    fn dedupe(&self, key: &str) -> Option<&str> {
        str_field(&self.task["schedule"]["dedupe"], key)
    }

    fn takes_dedupe_log(&self) -> bool {
        let hooks = webhooks(&self.state);
        WebhookState::take_log(&hooks.dedupe_log, &self.task_id, self.now)
    }

    /// `acceptWebhookDedupe`.
    fn window(&self, c: &Connection) -> rusqlite::Result<Admission> {
        let (task, now) = (&self.task_id, self.now);
        let replay = dedupe_key(self.dedupe("replayKey"), &self.request);
        if has_replay_key(c, task, &replay, now)? {
            if self.takes_dedupe_log() {
                self.entry
                    .record(c, "duplicate", self.verified, None, None)?;
            }
            return Ok(Admission::Duplicate);
        }
        let coalesce = dedupe_key(self.dedupe("coalesceKey"), &self.request);
        if coalesce.is_empty() {
            return Ok(Admission::Run);
        }
        let owner: Option<String> = c
            .query_row(
                "SELECT delivery_id FROM scheduled_task_webhook_pending
                 WHERE task_id = ?1 AND coalesce_key = ?2 AND state = 'pending' AND due_at > ?3",
                params![task, coalesce, now],
                |row| row.get(0),
            )
            .optional()?;
        let log = owner.is_none() || self.takes_dedupe_log();
        if owner.is_none() {
            if queue_full(&self.state, c, task, &self.queue_key)? {
                return Ok(Admission::Refused {
                    queue_full: true,
                    log: false,
                });
            }
            if let Some(refused) = reserve_run(&self.state, task, now) {
                return Ok(refused);
            }
        }
        let id = &self.delivery_id;
        claim_replay_key(c, task, &replay, owner.as_deref().unwrap_or(id), now)?;
        let request = json!({
            "method": self.request.method,
            "path": self.request.path,
            "query": self.request.query,
            "headers": self.request.headers,
            "bodyText": self.request.body_text,
        })
        .to_string();
        if let Some(owner) = owner {
            c.execute(
                "UPDATE scheduled_task_webhook_pending SET request_json = ?1,
                   delivery_ids_json = json_insert(delivery_ids_json, '$[#]', ?2)
                 WHERE delivery_id = ?3",
                params![request, id, owner],
            )?;
            self.entry.replace(c, &owner)?;
            if log {
                self.entry
                    .record(c, "coalesced", self.verified, None, None)?;
            }
            return Ok(Admission::Coalesced);
        }
        // An expired window is final, even if it has not been dispatched yet.
        c.execute(
            "UPDATE scheduled_task_webhook_pending SET state = 'dispatching'
             WHERE task_id = ?1 AND coalesce_key = ?2 AND state = 'pending' AND due_at <= ?3",
            params![task, coalesce, now],
        )?;
        let window = self.task["schedule"]["dedupe"]["coalesceWindowSeconds"]
            .as_i64()
            .unwrap_or(120);
        c.execute(
            "INSERT INTO scheduled_task_webhook_pending
               (delivery_id, task_id, coalesce_key, due_at, task_json, request_json, delivery_ids_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, json_array(?1))",
            params![
                id,
                task,
                coalesce,
                now + window * 1000,
                self.task.to_string(),
                request
            ],
        )?;
        self.entry
            .record(c, "accepted", self.verified, None, None)?;
        Ok(Admission::Pending)
    }

    /// `acceptImmediateWebhookDedupe`; a run it admits holds a place in the queue.
    fn immediate(&self, c: &Connection, rendered: &Rendered) -> rusqlite::Result<Admission> {
        let (task, now) = (&self.task_id, self.now);
        let replay = dedupe_key(self.dedupe("replayKey"), &self.request);
        if has_replay_key(c, task, &replay, now)? {
            if self.takes_dedupe_log() {
                self.entry
                    .record(c, "duplicate", self.verified, None, None)?;
            }
            return Ok(Admission::Duplicate);
        }
        if queue_full(&self.state, c, task, &self.queue_key)? {
            return Ok(Admission::Refused {
                queue_full: true,
                log: false,
            });
        }
        if let Some(refused) = reserve_run(&self.state, task, now) {
            return Ok(refused);
        }
        claim_replay_key(c, task, &replay, &self.delivery_id, now)?;
        self.entry
            .record(c, "accepted", self.verified, Some(rendered), None)?;
        *locked(&webhooks(&self.state).queued)
            .entry(self.queue_key.clone())
            .or_insert(0) += 1;
        Ok(Admission::Run)
    }
}

/// Gives a queue place back when the delivery it was taken for ends.
struct Queued {
    state: SharedState,
    key: String,
}

impl Drop for Queued {
    fn drop(&mut self) {
        let mut queued = locked(&webhooks(&self.state).queued);
        if let Some(count) = queued.get_mut(&self.key) {
            *count -= 1;
            if *count <= 0 {
                queued.remove(&self.key);
            }
        }
    }
}

/// `triggerWebhook`. Runs to its end even when the sender hangs up: a claimed delivery that
/// never runs, or a queue place never given back, would otherwise be left behind.
pub async fn trigger(state: &SharedState, delivery: Delivery) -> Answer {
    let owned = state.clone();
    let hook = delivery.hook_id.clone();
    let answer = tokio::spawn(async move {
        let relay = delivery.relay.as_ref().map(|relay| relay.id.clone());
        let mut claimed = false;
        let mut delivery_id = None;
        let result = deliver(&owned, &delivery, &mut claimed, &mut delivery_id).await;
        if result.is_err()
            && let Some(id) = delivery_id
        {
            let release_key = relay.is_none() || claimed;
            let _ = owned
                .write(move |c| {
                    if let Some(relay) = relay.filter(|_| claimed) {
                        release_claim(c, &relay)?;
                    }
                    if release_key {
                        release_replay(c, &id)?;
                    }
                    Ok(())
                })
                .await;
        }
        webhooks(&owned).invalidate_pending();
        result
    })
    .await;
    match answer {
        Ok(Ok(answer)) => answer,
        _ => {
            eprintln!("Webhook delivery failed (hook {hook})");
            Answer::error(500, "internal_error", "error")
        }
    }
}

fn release_claim(c: &Connection, relay: &str) -> rusqlite::Result<()> {
    c.execute(
        "DELETE FROM scheduled_task_webhook_relay_deliveries WHERE relay_delivery_id = ?1",
        [relay],
    )
    .map(|_| ())
}

async fn deliver(
    state: &SharedState,
    delivery: &Delivery,
    claimed: &mut bool,
    claimed_id: &mut Option<String>,
) -> TaskResult<Answer> {
    // Refused before any lookup or log, so a blocked hook neither runs nor records a delivery.
    if managed_policy::capability_denial("webhookTasks").is_some() {
        return Ok(Answer::error(403, "blocked_by_policy", "blocked_by_policy"));
    }
    let not_found = || Answer::error(404, "hook_not_found", "not_found");
    let task_id = js_trim(&delivery.hook_id).to_owned();
    if task_id.is_empty() {
        return Ok(not_found());
    }
    // A wrong token reads like an unknown hook, so the URL does not reveal which hooks exist.
    let Some(row) = super::find_stored(state, &task_id).await? else {
        return Ok(not_found());
    };
    if !row
        .webhook_token
        .as_deref()
        .is_some_and(|token| constant_time_equals(&delivery.token, token))
        || row.task["schedule"]["type"] != "webhook"
    {
        return Ok(not_found());
    }
    let task = row.task;
    let schedule = &task["schedule"];
    let now = now_ms();
    // Never later than now: a future time would pin the row in the log and pass any maximum age.
    let received_at = delivery
        .relay
        .as_ref()
        .and_then(|relay| super::parse_instant(&relay.received_at))
        .map_or(now, |at| at.min(now));
    let delivery_id = match &delivery.relay {
        Some(relay) => format!("delivery:relay:{}", relay.id),
        None => format!("delivery:{}", uuid::Uuid::new_v4()),
    };
    *claimed_id = Some(delivery_id.clone());
    if let Some(relay) = &delivery.relay {
        let (relay, task, at) = (relay.id.clone(), task_id.clone(), format_iso(now));
        let oldest = format_iso(now - RELAY_CLAIM_KEPT_MS);
        *claimed = write(state, RECORD_ERROR, Some(&task_id), move |c| {
            let claimed = c.execute(
                "INSERT INTO scheduled_task_webhook_relay_deliveries
                   (relay_delivery_id, task_id, seen_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (relay_delivery_id) DO NOTHING",
                params![relay, task, at],
            )? > 0;
            if claimed {
                c.execute(
                    "DELETE FROM scheduled_task_webhook_relay_deliveries WHERE seen_at < ?1",
                    [oldest],
                )?;
            }
            Ok(claimed)
        })
        .await?;
        if !*claimed {
            return Ok(Answer::accepted(&delivery_id, "duplicate"));
        }
    }
    let relay_id = delivery
        .relay
        .as_ref()
        .filter(|_| *claimed)
        .map(|relay| relay.id.clone());
    // A delivery the relay keeps holding gives up its claim, or its next attempt would read as
    // already delivered.
    let release = async |answer: Answer| {
        if let Some(relay) = relay_id.clone() {
            let _ = state.write(move |c| release_claim(c, &relay)).await;
        }
        answer
    };
    let entry = LogEntry::new(&delivery_id, &task_id, received_at, delivery);
    let log = async |outcome: &'static str,
                     verified: bool,
                     rendered: Option<Rendered>,
                     error: Option<String>|
           -> TaskResult<()> {
        let entry = entry.clone();
        write(state, RECORD_ERROR, Some(&task_id), move |c| {
            entry.record(c, outcome, verified, rendered.as_ref(), error.as_deref())
        })
        .await
    };
    let rate_limited = || Answer::error(429, "rate_limited", "rate_limited");
    let hooks = webhooks(state);

    // Floods stop before signature work or log writes; a valid delivery gives this back.
    let reservation = hooks.reservation();
    match WebhookState::take_rate(&hooks.rejected_rate, &task_id, now, reservation) {
        Slot::Allowed => {}
        slot => {
            if slot == Slot::FirstRejected {
                log("rate_limited", false, None, None).await?;
            }
            return Ok(release(rate_limited()).await);
        }
    }
    if task["enabled"] != true {
        log("disabled", false, None, None).await?;
        return Ok(Answer::error(409, "hook_disabled", "disabled"));
    }
    let signature = &schedule["signature"];
    let verified = !signature.is_null();
    if verified
        && !row.webhook_secret.as_deref().is_some_and(|secret| {
            verify_signature(signature, secret, &delivery.request.headers, &delivery.body)
        })
    {
        log("rejected_signature", false, None, None).await?;
        return Ok(Answer::error(
            401,
            "invalid_signature",
            "rejected_signature",
        ));
    }
    if schedule["maxDeliveryAgeMinutes"]
        .as_i64()
        .is_some_and(|minutes| now - received_at > minutes * MINUTE)
    {
        log("expired", verified, None, None).await?;
        return Ok(Answer::error(410, "delivery_too_old", "expired"));
    }
    let refund = || {
        if let Some(window) = locked(&hooks.rejected_rate).get_mut(&task_id) {
            window.accepted.retain(|(_, id)| *id != reservation);
        }
    };
    let filters = schedule["filters"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if let Some(failed) = template::failed_filter(filters, &delivery.request) {
        if WebhookState::take_log(&hooks.filtered_log, &task_id, now) {
            log("filtered", verified, None, Some(failed)).await?;
        }
        refund();
        return Ok(release(Answer::accepted(&delivery_id, "filtered")).await);
    }
    let has_dedupe = schedule.get("dedupe").is_some_and(Value::is_object);
    let run_window_full = || {
        locked(&hooks.rate).get(&task_id).is_some_and(|window| {
            window
                .accepted
                .iter()
                .filter(|(at, _)| now - at < MINUTE)
                .count()
                >= RATE_LIMIT_PER_MINUTE
        })
    };
    if !has_dedupe && run_window_full() {
        let slot = WebhookState::take_rate(&hooks.rate, &task_id, now, hooks.reservation());
        if slot == Slot::FirstRejected {
            log("rate_limited", false, None, None).await?;
        }
        return Ok(release(rate_limited()).await);
    }
    let queue_key = format!(
        "{task_id}\u{0}{}",
        str_field(&task, "createdAt").unwrap_or_default()
    );
    let admit = Arc::new(Admit {
        state: state.clone(),
        task: task.clone(),
        task_id: task_id.clone(),
        queue_key: queue_key.clone(),
        delivery_id: delivery_id.clone(),
        request: delivery.request.clone(),
        entry: entry.clone(),
        verified,
        now,
    });
    let refused = async |queue_full: bool, first: bool| -> TaskResult<Answer> {
        refund();
        if first {
            log("rate_limited", false, None, None).await?;
        }
        Ok(release(if queue_full {
            Answer::error(429, "queue_full", "queue_full")
        } else {
            rate_limited()
        })
        .await)
    };
    if has_dedupe {
        let window = admit.clone();
        match write(state, DEDUPE_ERROR, None, move |c| window.window(c)).await? {
            Admission::Run => {}
            Admission::Refused { queue_full, log } => return refused(queue_full, log).await,
            Admission::Duplicate => {
                refund();
                return Ok(release(Answer::accepted(&delivery_id, "duplicate")).await);
            }
            Admission::Pending => {
                refund();
                *claimed = false;
                return Ok(Answer::accepted(&delivery_id, "accepted"));
            }
            // Coalesced requests keep their validation slot, which bounds their writes.
            Admission::Coalesced => {
                *claimed = false;
                return Ok(Answer::accepted(&delivery_id, "coalesced"));
            }
        }
    }
    let prompt = str_field(&task, "prompt").unwrap_or_default();
    let rendered = template::render(prompt, &delivery.request, &random_hex()?, false);
    if too_long(&rendered.prompt) {
        log(
            "dispatch_failed",
            verified,
            Some(rendered),
            Some(PROMPT_TOO_LONG.to_owned()),
        )
        .await?;
        let id = delivery_id.clone();
        write(state, DEDUPE_ERROR, None, move |c| release_replay(c, &id)).await?;
        return Ok(release(Answer::accepted(&delivery_id, "prompt_too_long")).await);
    }
    refund();
    let text = rendered.prompt.clone();
    match write(state, DEDUPE_ERROR, None, move |c| {
        admit.immediate(c, &rendered)
    })
    .await?
    {
        Admission::Refused { queue_full, log } => return refused(queue_full, log).await,
        Admission::Duplicate => {
            return Ok(release(Answer::accepted(&delivery_id, "duplicate")).await);
        }
        _ => {}
    }
    let queued = Queued {
        state: state.clone(),
        key: queue_key,
    };
    let permit = hooks.permit(&task_id);
    let (owned, id) = (state.clone(), delivery_id.clone());
    tokio::spawn(async move {
        let _queued = queued;
        let _permit = permit.acquire_owned().await;
        run_delivery(&owned, &task, &id, &text).await;
    });
    *claimed = false;
    Ok(Answer::accepted(&delivery_id, "accepted"))
}

/// The run of one delivery (`runTask`'s `webhook` argument).
pub struct WebhookRun<'a> {
    pub delivery_id: &'a str,
    pub prompt: &'a str,
    /// Set once the run's command was accepted.
    pub dispatched: bool,
    /// Why the delivery no longer applies.
    pub skipped: Option<String>,
}

impl WebhookRun<'_> {
    /// `WebhookDeliverySkipped`.
    pub fn skip(&mut self, reason: &str) -> TaskError {
        self.skipped = Some(reason.to_owned());
        TaskError::new(reason, None)
    }
}

/// `runWebhookDelivery`: false when a pending window must retry the same command to finish its
/// bookkeeping.
async fn run_delivery(state: &SharedState, task: &Value, delivery: &str, prompt: &str) -> bool {
    let mut run = WebhookRun {
        delivery_id: delivery,
        prompt,
        dispatched: false,
        skipped: None,
    };
    let result = run_task_for(state, task.clone(), Trigger::Webhook, None, Some(&mut run)).await;
    let id = delivery.to_owned();
    match result {
        Ok(report) if !report.dispatch_failed => true,
        Ok(_) => fail_delivery(state, id, "The run failed to start.".into()).await,
        Err(_) if run.skipped.is_some() => {
            fail_delivery(state, id, run.skipped.unwrap_or_default()).await
        }
        Err(_) if run.dispatched => {
            let message = "The run started, but completion could not be recorded.";
            let _ = state.write(move |c| mark_failed(c, &id, message)).await;
            false
        }
        Err(_) => {
            let (task_id, created) = (
                str_field(task, "id").unwrap_or_default().to_owned(),
                str_field(task, "createdAt").unwrap_or_default().to_owned(),
            );
            let _ = state
                .write(move |c| {
                    mark_failed(c, &id, "The run failed to start.")?;
                    let counted = c.execute(
                        "UPDATE scheduled_task_webhook_pending SET state = 'failed'
                         WHERE delivery_id = ?1 AND state = 'running'",
                        [&id],
                    )?;
                    if counted > 0 {
                        c.execute(
                            "UPDATE scheduled_tasks SET run_count = run_count + 1
                             WHERE task_id = ?1 AND created_at = ?2",
                            params![task_id, created],
                        )?;
                    }
                    release_failed(c, &id)
                })
                .await;
            true
        }
    }
}

async fn fail_delivery(state: &SharedState, delivery: String, message: String) -> bool {
    let _ = state
        .write(move |c| {
            mark_failed(c, &delivery, &message)?;
            release_failed(c, &delivery)
        })
        .await;
    true
}

/// `dispatchPending`: runs the coalescing windows that ended, one worker per task.
pub async fn dispatch_pending(state: &SharedState) {
    let hooks = webhooks(state);
    let now = now_ms();
    let version = {
        let hint = locked(&hooks.pending);
        if hint
            .hint
            .is_some_and(|(due, checked)| due > now && now - checked < DUE_HINT_MAX_AGE_MS)
        {
            return;
        }
        hint.version
    };
    let Ok((tasks, next)) = state
        .write(move |c| {
            c.execute(
                "UPDATE scheduled_task_webhook_pending SET state = 'dispatching'
                 WHERE state = 'pending' AND due_at <= ?1",
                [now],
            )?;
            let tasks = c
                .prepare(
                    "SELECT DISTINCT task_id FROM scheduled_task_webhook_pending
                     WHERE state IN ('dispatching', 'running', 'completed', 'failed')",
                )?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let next: Option<i64> = c.query_row(
                "SELECT MIN(due_at) FROM scheduled_task_webhook_pending WHERE state = 'pending'",
                [],
                |row| row.get(0),
            )?;
            Ok((tasks, next))
        })
        .await
    else {
        return;
    };
    // Workers can leave rows behind to retry, so polling goes on while any are claimed.
    if tasks.is_empty() {
        let mut hint = locked(&hooks.pending);
        if hint.version == version {
            hint.hint = Some((next.unwrap_or(i64::MAX), now));
        }
        return;
    }
    for task in tasks {
        if !locked(&hooks.in_flight).insert(task.clone()) {
            continue;
        }
        let state = state.clone();
        tokio::spawn(async move {
            let permit = webhooks(&state).permit(&task);
            {
                let _permit = permit.acquire().await;
                if drain_pending(&state, &task).await.is_err() {
                    eprintln!("Pending webhook dispatch failed (task {task})");
                }
            }
            locked(&webhooks(&state).in_flight).remove(&task);
        });
    }
}

async fn drain_pending(state: &SharedState, task_id: &str) -> rusqlite::Result<()> {
    loop {
        let key = task_id.to_owned();
        let entry = state
            .read(move |c| {
                let entry = c
                    .query_row(
                        "SELECT delivery_id, task_json, request_json, state
                         FROM scheduled_task_webhook_pending
                         WHERE task_id = ?1
                           AND state IN ('dispatching', 'running', 'completed', 'failed')
                         ORDER BY due_at, rowid LIMIT 1",
                        [&key],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                            ))
                        },
                    )
                    .optional()?;
                let current = c
                    .query_row(
                        &format!("SELECT {COLUMNS} FROM scheduled_tasks WHERE task_id = ?1"),
                        [&key],
                        read_row,
                    )
                    .optional()?
                    .flatten();
                Ok(entry.map(|entry| (entry, current)))
            })
            .await?;
        let Some(((id, task_json, request_json, status), current)) = entry else {
            return Ok(());
        };
        let remove = |c: &Connection, id: &str| {
            c.execute(
                "DELETE FROM scheduled_task_webhook_pending WHERE delivery_id = ?1",
                [id],
            )
            .map(|_| ())
        };
        if status == "completed" || status == "failed" {
            state
                .write(move |c| {
                    if status == "failed" {
                        mark_failed(c, &id, "The run failed to start.")?;
                        release_failed(c, &id)?;
                    }
                    remove(c, &id)
                })
                .await?;
            continue;
        }
        let snapshot: Option<Value> = serde_json::from_str(&task_json).ok();
        let request = decode_request(&request_json);
        let frame = random_hex().ok();
        let (Some(mut task), Some(request), Some(frame)) = (snapshot, request, frame) else {
            state
                .write(move |c| {
                    mark_failed(c, &id, "The pending webhook payload could not be prepared.")?;
                    release_failed(c, &id)?;
                    remove(c, &id)
                })
                .await?;
            continue;
        };
        // A running row was already sent, so recovery keeps the prompt it was sent with. The
        // snapshot keeps the identity a run checks; the prompt is the one saved now.
        let mut edited = None;
        if status == "dispatching"
            && let Some(current) = current.map(|row| row.task)
            && current["createdAt"] == task["createdAt"]
            && current["prompt"] != task["prompt"]
        {
            task["prompt"] = current["prompt"].clone();
            edited = Some(task.to_string());
        }
        let rendered = template::render(
            str_field(&task, "prompt").unwrap_or_default(),
            &request,
            &frame,
            false,
        );
        if too_long(&rendered.prompt) {
            state
                .write(move |c| {
                    mark_failed(c, &id, PROMPT_TOO_LONG)?;
                    release_failed(c, &id)?;
                    remove(c, &id)
                })
                .await?;
            continue;
        }
        let prompt = rendered.prompt.clone();
        let key = id.clone();
        state
            .write(move |c| {
                if let Some(task) = edited {
                    c.execute(
                        "UPDATE scheduled_task_webhook_pending SET task_json = ?1
                         WHERE delivery_id = ?2",
                        params![task, key],
                    )?;
                }
                c.execute(
                    "UPDATE scheduled_task_webhook_deliveries SET outcome = 'accepted',
                       error = NULL, rendered_prompt = ?1, missing_fields_json = ?2
                     WHERE delivery_id = ?3",
                    params![
                        logged_prompt(&rendered.prompt),
                        json!(rendered.missing).to_string(),
                        key
                    ],
                )
            })
            .await?;
        if !run_delivery(state, &task, &id, &prompt).await {
            return Ok(());
        }
        state.write(move |c| remove(c, &id)).await?;
    }
}

fn decode_request(text: &str) -> Option<WebhookRequest> {
    let mut value: Value = serde_json::from_str(text).ok()?;
    let mut text = |key: &str| match value.get_mut(key).map(Value::take) {
        Some(Value::String(text)) => Some(text),
        _ => None,
    };
    let (method, path, query, body_text) = (
        text("method")?,
        text("path")?,
        text("query")?,
        text("bodyText")?,
    );
    let Some(Value::Object(headers)) = value.get_mut("headers").map(Value::take) else {
        return None;
    };
    Some(WebhookRequest {
        method,
        path,
        query,
        headers,
        body_text,
    })
}

/// `relayHookBaseUrl`: where the T3 Connect relay receives this server's hooks, once linked.
pub fn relay_hook_base_url(secrets_dir: &std::path::Path) -> Option<String> {
    let store = crate::secrets::SecretStore::new(secrets_dir.to_path_buf());
    let read = |name: &str| store.get(name).ok().flatten();
    let relay = String::from_utf8_lossy(&read("cloud-relay-url")?).into_owned();
    let config: Value = serde_json::from_slice(&read("cloud-endpoint-runtime-config")?).ok()?;
    let key = str_field(&config, "tunnelName")?
        .trim()
        .rsplit('-')
        .next()?;
    let relay = relay.trim_end_matches('/');
    let hex = key.len() == 16
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    (!relay.is_empty() && hex).then(|| format!("{relay}/v1/hooks/{key}"))
}

/// `RelayDeliveryProof.verify`: the relay's delivery id and receive time count only with a proof
/// signed by the relay's mint key that names exactly this delivery.
pub fn verify_relay_delivery(
    secrets_dir: &std::path::Path,
    environment_id: &str,
    headers: &Map<String, Value>,
    hook_id: &str,
) -> Option<RelayDelivery> {
    let header = |name: &str| headers.get(name).and_then(Value::as_str);
    let proof = header("x-t3-relay-delivery")?;
    let id = header("x-t3-relay-delivery-id")?;
    let received_at = header("x-t3-relay-received-at")?;
    let store = crate::secrets::SecretStore::new(secrets_dir.to_path_buf());
    let read = |name: &str| -> Option<String> {
        store
            .get(name)
            .ok()
            .flatten()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    };
    let key = read("cloud-mint-ed25519-public-key")?;
    let issuer = read("cloud-relay-issuer").or_else(|| read("cloud-relay-url"))?;
    let claims = verify_relay_jwt(
        &key,
        proof,
        "t3-relay-hook-delivery+jwt",
        js_trim(&issuer).trim_end_matches('/'),
        &format!("t3-env:{environment_id}"),
        MAX_PROOF_AGE_S,
        now_ms(),
    )?;
    let claim = |name: &str| claims[name].as_str().map(js_trim);
    (claim("environmentId") == Some(environment_id)
        && claim("deliveryId") == Some(id)
        && claim("receivedAt") == Some(received_at)
        && claim("hookId") == Some(hook_id)
        && claim("sub").is_some_and(|sub| !sub.is_empty())
        && claim("jti").is_some_and(|jti| !jti.is_empty())
        && claims["aud"].is_string()
        && claims["exp"].is_number())
    .then(|| RelayDelivery {
        id: id.to_owned(),
        received_at: received_at.to_owned(),
    })
}

/// The Ed25519 key of an SPKI PEM.
fn ed25519_public_key(pem: &str) -> Option<[u8; 32]> {
    const SPKI_PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    let pem = pem.replace("\\n", "\n");
    let body = pem
        .trim()
        .strip_prefix("-----BEGIN PUBLIC KEY-----")?
        .strip_suffix("-----END PUBLIC KEY-----")?;
    let der = base64::engine::general_purpose::STANDARD
        .decode(body.split_whitespace().collect::<String>())
        .ok()?;
    der.strip_prefix(&SPKI_PREFIX)?.try_into().ok()
}

/// `verifyRelayJwt`: an EdDSA token of this type, issuer and audience, within its lifetime.
pub fn verify_relay_jwt(
    public_key: &str,
    token: &str,
    typ: &str,
    issuer: &str,
    audience: &str,
    max_age_s: f64,
    now: i64,
) -> Option<Value> {
    let key = ed25519_public_key(public_key)?;
    let decode = |part: &str| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(part)
            .ok()
    };
    let (signed, signature) = token.rsplit_once('.')?;
    let (header, payload) = signed.split_once('.')?;
    let head: Value = serde_json::from_slice(&decode(header)?).ok()?;
    if head["alg"] != "EdDSA"
        || head.get("crit").is_some()
        || !head["typ"]
            .as_str()
            .is_some_and(|found| found.eq_ignore_ascii_case(typ))
    {
        return None;
    }
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(signed.as_bytes(), &decode(signature)?)
        .ok()?;
    let claims: Value = serde_json::from_slice(&decode(payload)?).ok()?;
    let now = now as f64 / 1000.0;
    let time = |name: &str| claims.get(name).map(Value::as_f64);
    let for_us = match &claims["aud"] {
        Value::String(aud) => aud == audience,
        Value::Array(all) => all.iter().any(|aud| aud == audience),
        _ => false,
    };
    let issued = time("iat")??;
    let live = time("exp").is_none_or(|exp| exp.is_some_and(|exp| now < exp + CLOCK_TOLERANCE_S))
        && time("nbf").is_none_or(|nbf| nbf.is_some_and(|nbf| nbf <= now + CLOCK_TOLERANCE_S))
        && issued <= now + CLOCK_TOLERANCE_S
        && now - issued <= max_age_s + CLOCK_TOLERANCE_S;
    (claims["iss"] == issuer && for_us && live).then_some(claims)
}
