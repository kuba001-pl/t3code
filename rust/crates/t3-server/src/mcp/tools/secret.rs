//! `request_secret` (`OrchestratorMcpService.requestSecret`) and `SecretRequests`: a card asks the
//! user, whose answer stays in the secret store behind a one-use ref (or moves to an owner-only
//! file for a `file` request); orchestration records only the card's status. A secret the user
//! already pasted goes straight to such a file, with no card.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hmac::{Hmac, Mac as _};
use serde_json::{Map, Value, json};
use sha2::Sha256;

use super::delegate::{acts_as_caller, latest_active_run, read_runs, stable_command_id};
use super::{failure, ok};
use crate::SharedState;
use crate::host::assets::store::hex;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;
use crate::secrets::SecretStore;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const SECRET_REF_PREFIX: &str = "secret-ref:";
const SECRET_REF_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// `SECRET_REQUEST_UNSAVED_NOTE`.
fn unsaved_note(status: &str) -> &'static str {
    match status {
        "declined" => {
            "The user declined. Don't ask for it in chat or another way; say what's blocked and go on without it."
        }
        "cancelled" => {
            "The card closed with the run. Ask again with a new clientRequestId only if the secret is still needed."
        }
        _ => {
            "No answer in time. Don't ask in chat; ask again with a new clientRequestId only if it is still needed."
        }
    }
}

/// `SecretRequestError`'s message per reason.
pub fn failure_message(reason: &str) -> &'static str {
    match reason {
        "load_failed" => "Could not load the secret request.",
        "not_found" => "This secret request no longer exists.",
        "already_answered" => "This secret request was already answered.",
        "fields_mismatch" => {
            "This request asks for different values. Update the app and try again."
        }
        "agent_stopped" => "The agent that asked has stopped, so this secret can't be used.",
        "store_failed" => "Could not store the secret.",
        "reference_unreadable" => "Could not read the secret from the secret provider.",
        "record_failed" => "Saved the secret, but could not update the request.",
        "invalid_ref" => "That secretRef is not valid.",
        "read_failed" => "Could not read the secret.",
        "ref_unavailable" => {
            "That secretRef was already used or does not exist. Ask the user again with request_secret."
        }
        "ref_expired" => "That secretRef expired. Ask the user again with request_secret.",
        "consume_failed" => "Could not use that secretRef. Try again.",
        _ => "This secret request does not deliver a file.",
    }
}

fn terminal(status: &str) -> bool {
    matches!(
        status,
        "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back"
    )
}

/// The card's `secret_request.record` command, without its status.
struct Card {
    state: SharedState,
    command: Value,
    command_id: Box<dyn Fn(&str) -> String + Send + Sync>,
}

impl Card {
    async fn record(&self, status: &str) -> Result<(), String> {
        let mut command = self.command.clone();
        command["commandId"] = json!((self.command_id)(status));
        command["secretStatus"] = json!(status);
        Box::pin(self.state.orchestrator.dispatch_server_json(command))
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// Only the call can hand the agent its ref, so the card must not outlive it: a timeout, a failed
/// wait or an aborted call closes it as cancelled.
struct CloseCard(Option<std::sync::Arc<Card>>);

impl Drop for CloseCard {
    fn drop(&mut self) {
        if let Some(card) = self.0.take() {
            tokio::spawn(async move {
                if let Err(error) = card.record("cancelled").await {
                    eprintln!("Could not close a secret request card: {error}");
                }
            });
        }
    }
}

enum Waited {
    Answered(String),
    Cancelled,
}

async fn read_card(state: &SharedState, item_id: &str) -> Result<Option<Value>, String> {
    let id = item_id.to_owned();
    state
        .read(move |connection| {
            crate::orchestration::sink::read_payload(
                connection,
                "orchestration_v2_projection_turn_items",
                "turn_item_id",
                &id,
            )
        })
        .await
        .map_err(|error| error.to_string())
}

/// Waits for the card's answer while the run that asked is live on the same root.
async fn wait_for_answer(
    state: &SharedState,
    card: &Card,
    thread_id: &str,
    item_id: &str,
    run_id: &str,
    node_id: &str,
) -> Result<Waited, Value> {
    let unreadable = |message: String| {
        failure(
            "orchestration_error",
            &format!("Unable to read the secret request: {message}"),
        )
    };
    let close = || async {
        card.record("cancelled").await.map_err(|message| {
            failure(
                "orchestration_error",
                &format!("Could not record the secret request: {message}"),
            )
        })
    };
    loop {
        let item = read_card(state, item_id)
            .await
            .map_err(unreadable)?
            .filter(|item| item["threadId"] == thread_id);
        let runs = read_runs(state, thread_id).await?;
        let current = runs.iter().find(|run| run["id"] == run_id);
        let live = current.filter(|run| !terminal(run["status"].as_str().unwrap_or_default()));
        if let Some(item) = item
            .filter(|item| item["type"] == "secret_request" && item["secretStatus"] != "pending")
        {
            let status = item["secretStatus"].as_str().unwrap_or_default();
            if status != "cancelled" {
                return Ok(Waited::Answered(status.to_owned()));
            }
            return Ok(Waited::Cancelled);
        }
        let Some(live) = live else {
            close().await?;
            return Ok(Waited::Cancelled);
        };
        // A steering restart replaced the run's root, so this request belonged to the superseded
        // attempt: its card can never be answered into it, and the call must stop blocking.
        if live["rootNodeId"] != node_id {
            close().await?;
            return Ok(Waited::Cancelled);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[allow(clippy::too_many_lines)]
pub async fn request(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = acts_as_caller(state, caller).await?;
    let runs = read_runs(state, &thread.thread_id).await?;
    let Some(run) = latest_active_run(&runs)
        .filter(|run| {
            !run["rootNodeId"].is_null()
                && run["providerInstanceId"] == thread.provider_instance_id.as_str()
        })
        .cloned()
    else {
        return Err(failure(
            "parent_not_active",
            "Asking for a secret requires an active run owned by this MCP provider session.",
        ));
    };
    let secret_ref = str_field(args, "delivery") == Some("secretRef");
    let value = str_field(args, "value");
    if args.get("fields").is_some() && (value.is_some() || secret_ref) {
        return Err(failure(
            "invalid_request",
            "`fields` values are saved as files. Leave out `value` and `delivery: \"secretRef\"`.",
        ));
    }
    let delivery = if args.get("fields").is_some() {
        Some("file")
    } else {
        str_field(args, "delivery")
    };
    let request_key = str_field(args, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    // A secret the user already pasted needs no card: it goes straight to a file.
    if let Some(value) = value {
        if secret_ref {
            return Err(failure(
                "invalid_request",
                "A pasted `value` is saved as a file. Leave out `delivery: \"secretRef\"`.",
            ));
        }
        let item = format!("pasted\0{}\0{request_key}", caller.request_namespace());
        let secrets = state.config.secrets_dir();
        let file = save_pasted(&secrets, &thread.thread_id, &item, value)
            .map_err(|_| failure("orchestration_error", failure_message("store_failed")))?;
        return ok(json!({"status": "saved", "file": file.to_string_lossy()}));
    }
    let thread_id = thread.thread_id.clone();
    let run_id = str_field(&run, "id").unwrap_or_default().to_owned();
    let node_id = str_field(&run, "rootNodeId").unwrap_or_default().to_owned();
    let key = format!("{run_id}:{request_key}");
    let part = super::threads::uri_component;
    let item_id = format!(
        "turn-item:secret-request:{}:{}",
        part(&thread_id),
        part(&key)
    );
    let mut command = json!({
        "type": "secret_request.record",
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": node_id,
        "turnItemId": item_id,
        "label": args["label"],
        "reason": args["reason"],
    });
    for name in ["url", "placeholder"] {
        if let Some(value) = args.get(name).filter(|v| !v.is_null()) {
            command[name] = value.clone();
        }
    }
    if delivery == Some("file") {
        command["delivery"] = json!("file");
    }
    if let Some(fields) = args.get("fields").filter(|v| !v.is_null()) {
        command["fields"] = fields.clone();
    }
    let id_caller = caller.clone();
    let id_key = key.clone();
    let card = std::sync::Arc::new(Card {
        state: state.clone(),
        command,
        command_id: Box::new(move |status| {
            stable_command_id(&id_caller, &id_key, &format!("secret-{status}"))
        }),
    });
    card.record("pending").await.map_err(|message| {
        failure(
            "orchestration_error",
            &format!("Could not record the secret request: {message}"),
        )
    })?;
    let mut close = CloseCard(Some(card.clone()));
    let timeout = args["timeoutMs"]
        .as_u64()
        .map_or(DEFAULT_TIMEOUT, Duration::from_millis)
        .min(MAX_TIMEOUT);
    let waited = tokio::time::timeout(
        timeout,
        wait_for_answer(state, &card, &thread_id, &item_id, &run_id, &node_id),
    )
    .await;
    let status = match waited {
        Ok(Ok(waited)) => {
            close.0 = None;
            match waited {
                Waited::Answered(status) => status,
                Waited::Cancelled => "cancelled".to_owned(),
            }
        }
        Ok(Err(failed)) => return Err(failed),
        Err(_) => {
            close.0 = None;
            if let Err(error) = card.record("cancelled").await {
                eprintln!("Could not close a secret request card: {error}");
            }
            match read_card(state, &item_id).await {
                Ok(Some(item))
                    if item["type"] == "secret_request"
                        && (item["secretStatus"] == "saved"
                            || item["secretStatus"] == "declined") =>
                {
                    item["secretStatus"].as_str().unwrap_or_default().to_owned()
                }
                _ => "timed_out".to_owned(),
            }
        }
    };
    if status != "saved" {
        return ok(json!({"status": status, "note": unsaved_note(&status)}));
    }
    if delivery == Some("file") {
        let mut out = json!({"status": status});
        match save_to_file(state, &thread_id, &item_id).await {
            Ok(Delivered::File(file)) => out["file"] = json!(file),
            Ok(Delivered::Files(files)) => out["files"] = Value::Object(files),
            Err(reason) => return Err(failure("orchestration_error", failure_message(reason))),
        }
        return ok(out);
    }
    let secrets = state.config.secrets_dir();
    match saved_ref(&secrets, &thread_id, &item_id) {
        Some(secret_ref) => ok(json!({"status": status, "secretRef": secret_ref})),
        None => Err(failure(
            "orchestration_error",
            "The user saved the secret, but it could not be read. Ask again with a new clientRequestId.",
        )),
    }
}

/// `refFor` without the `secret-ref:` prefix: the HMAC of the thread, item and field, keyed by
/// the hex text of the store's salt.
fn ref_name(secrets: &Path, thread_id: &str, item: &str) -> std::io::Result<String> {
    let salt =
        SecretStore::new(secrets.to_path_buf()).get_or_create_random("secret-request-salt", 32)?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(hex(&salt).as_bytes()).expect("hmac accepts any key length");
    mac.update(format!("{thread_id}\0{item}").as_bytes());
    let mut name = hex(&mac.finalize().into_bytes());
    name.truncate(32);
    Ok(name)
}

/// The ref of a card's value: the item, or the item and one of its fields.
fn field_ref(
    secrets: &Path,
    thread_id: &str,
    item_id: &str,
    field: Option<&str>,
) -> std::io::Result<String> {
    match field {
        None => ref_name(secrets, thread_id, item_id),
        Some(field) => ref_name(secrets, thread_id, &format!("{item_id}\0{field}")),
    }
}

fn store_name(name: &str) -> String {
    format!("secret-request-{name}")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// `savedRef`.
fn saved_ref(secrets: &Path, thread_id: &str, item_id: &str) -> Option<String> {
    let name = field_ref(secrets, thread_id, item_id, None).ok()?;
    SecretStore::new(secrets.to_path_buf())
        .get(&store_name(&name))
        .ok()
        .flatten()
        .map(|_| format!("{SECRET_REF_PREFIX}{name}"))
}

/// One answer, consume or delivery at a time, as Node's `answerLock` and `consumeLock`.
static ANSWER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CONSUME_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn consume_lock() -> std::sync::MutexGuard<'static, ()> {
    CONSUME_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn field_names(item: &Value) -> Vec<Option<String>> {
    match item["fields"].as_array() {
        Some(fields) => fields
            .iter()
            .map(|field| field["name"].as_str().map(str::to_owned))
            .collect(),
        None => vec![None],
    }
}

fn remove_answered(secrets: &Path, thread_id: &str, item: &Value) {
    let store = SecretStore::new(secrets.to_path_buf());
    let item_id = item["id"].as_str().unwrap_or_default();
    for field in field_names(item) {
        if let Ok(name) = field_ref(secrets, thread_id, item_id, field.as_deref()) {
            let _ = store.remove(&store_name(&name));
        }
    }
}

/// `answerValues`: the answer's value per field, or `None` when it does not answer exactly those.
fn answer_values(item: &Value, answer: &Value) -> Option<Vec<(Option<String>, String)>> {
    let trimmed = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let Some(fields) = item["fields"].as_array() else {
        return answer
            .get("secret")
            .and_then(trimmed)
            .map(|v| vec![(None, v)]);
    };
    let values = answer.get("values")?.as_object()?;
    if values.len() != fields.len() {
        return None;
    }
    fields
        .iter()
        .map(|field| {
            let name = field["name"].as_str()?;
            Some((Some(name.to_owned()), values.get(name).and_then(trimmed)?))
        })
        .collect()
}

/// `SecretRequests.answer` for a card already found pending: stores the values first, then
/// records the status, so racing answers cannot overwrite values or show saved before storage.
pub async fn answer_pending(
    state: &SharedState,
    thread_id: &str,
    project_id: &str,
    item: &Value,
    answer: &Value,
) -> Result<(), &'static str> {
    let secrets = state.config.secrets_dir();
    let values = match answer["type"].as_str() {
        Some("decline") => None,
        Some("reference") if item.get("fields").is_none_or(Value::is_null) => {
            let settings = state.host.settings.get();
            let read =
                crate::host::checks::read_secret_references(&settings, &[&answer["reference"]])
                    .await;
            let value = read.into_iter().next().flatten();
            Some(vec![(None, value.ok_or("reference_unreadable")?)])
        }
        _ => Some(answer_values(item, answer).ok_or("fields_mismatch")?),
    };
    let item_id = item["id"].as_str().unwrap_or_default();
    if let Some(values) = &values {
        let store = SecretStore::new(secrets.clone());
        let saved_at = now_ms();
        for (field, value) in values {
            let stored = (|| {
                let name = store_name(&field_ref(&secrets, thread_id, item_id, field.as_deref())?);
                if store.get(&name)?.is_none() {
                    let encoded =
                        json!({"projectId": project_id, "value": value, "savedAt": saved_at});
                    store.set(&name, encoded.to_string().as_bytes())?;
                }
                std::io::Result::Ok(())
            })();
            if stored.is_err() {
                remove_answered(&secrets, thread_id, item);
                return Err("store_failed");
            }
        }
    }
    let status = if values.is_some() {
        "saved"
    } else {
        "declined"
    };
    let mut command = json!({
        "type": "secret_request.record",
        "commandId": format!("secret-request:{item_id}:{status}"),
        "threadId": thread_id,
        "runId": item["runId"],
        "nodeId": item["nodeId"],
        "turnItemId": item_id,
        "label": item["label"],
        "reason": item["reason"],
    });
    for key in ["url", "placeholder", "delivery", "fields"] {
        if let Some(value) = item.get(key).filter(|v| !v.is_null()) {
            command[key] = value.clone();
        }
    }
    command["secretStatus"] = json!(status);
    if Box::pin(state.orchestrator.dispatch_server_json(command))
        .await
        .is_err()
    {
        // Clear failed saves so the pending card can be answered again.
        if values.is_some() {
            remove_answered(&secrets, thread_id, item);
        }
        return Err("record_failed");
    }
    if values.is_none() {
        return Ok(());
    }
    // The wait may have closed the card; unrecorded answers go, because no one receives their refs.
    let card = read_card(state, item_id)
        .await
        .map_err(|_| "record_failed")?;
    if card.is_some_and(|card| card["type"] == "secret_request" && card["secretStatus"] != "saved")
    {
        remove_answered(&secrets, thread_id, item);
        return Err("agent_stopped");
    }
    Ok(())
}

/// Serializes `answer_pending` (`answerLock`).
pub async fn answer_locked(
    state: &SharedState,
    thread_id: &str,
    project_id: &str,
    item: &Value,
    answer: &Value,
) -> Result<(), &'static str> {
    let _held = ANSWER_LOCK.lock().await;
    answer_pending(state, thread_id, project_id, item, answer).await
}

/// `readRef`: a live ref's value, left in the store.
fn read_ref(secrets: &Path, secret_ref: &str, project_id: &str) -> Result<String, &'static str> {
    let name = secret_ref
        .strip_prefix(SECRET_REF_PREFIX)
        .filter(|name| name.len() == 32 && name.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')))
        .ok_or("invalid_ref")?;
    let store = SecretStore::new(secrets.to_path_buf());
    let stored = store
        .get(&store_name(name))
        .map_err(|_| "read_failed")?
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|stored| {
            stored["projectId"] == project_id
                && stored["value"].is_string()
                && stored["savedAt"].is_number()
        })
        .ok_or("ref_unavailable")?;
    if now_ms() - stored["savedAt"].as_f64().unwrap_or_default() as i64 > SECRET_REF_TTL_MS {
        let _ = store.remove(&store_name(name));
        return Err("ref_expired");
    }
    Ok(stored["value"].as_str().unwrap_or_default().to_owned())
}

/// `consume`: one use, so the value is handed out only once its stored copy is gone.
pub fn consume(secrets: &Path, secret_ref: &str, project_id: &str) -> Result<String, &'static str> {
    let _held = consume_lock();
    let value = read_ref(secrets, secret_ref, project_id)?;
    let name = &secret_ref[SECRET_REF_PREFIX.len()..];
    SecretStore::new(secrets.to_path_buf())
        .remove(&store_name(name))
        .map_err(|_| "consume_failed")?;
    Ok(value)
}

enum Delivered {
    File(String),
    Files(Map<String, Value>),
}

/// `saveToFile`: a saved `file` request's values move to owner-only files, one per field.
async fn save_to_file(
    state: &SharedState,
    thread_id: &str,
    item_id: &str,
) -> Result<Delivered, &'static str> {
    let item = read_card(state, item_id)
        .await
        .map_err(|_| "load_failed")?
        .filter(|item| item["threadId"] == thread_id)
        .filter(|item| {
            item["type"] == "secret_request"
                && item["secretStatus"] == "saved"
                && item["delivery"] == "file"
        })
        .ok_or("not_a_file_request")?;
    let tid = thread_id.to_owned();
    let project_id: String = state
        .read(move |connection| {
            connection.query_row(
                "SELECT project_id FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                [&tid],
                |row| row.get(0),
            )
        })
        .await
        .map_err(|_| "load_failed")?;
    let secrets = state.config.secrets_dir();
    let dir = secrets.join("files");
    let store = SecretStore::new(secrets.clone());
    let deliver = |field: Option<&str>| -> Result<String, &'static str> {
        let name = field_ref(&secrets, thread_id, item_id, field).map_err(|_| "store_failed")?;
        let file = dir.join(&name);
        // The stored value goes only after the file is complete, so a failed write can retry.
        if !file.exists() {
            let value = read_ref(&secrets, &format!("{SECRET_REF_PREFIX}{name}"), &project_id)?;
            write_secret_file(&dir, &file, &value).map_err(|_| "store_failed")?;
        }
        store
            .remove(&store_name(&name))
            .map_err(|_| "consume_failed")?;
        Ok(file.to_string_lossy().into_owned())
    };
    let _held = consume_lock();
    match item["fields"].as_array() {
        None => Ok(Delivered::File(deliver(None)?)),
        Some(fields) => {
            let mut files = Map::new();
            for field in fields {
                let name = field["name"].as_str().unwrap_or_default();
                files.insert(name.to_owned(), json!(deliver(Some(name))?));
            }
            Ok(Delivered::Files(files))
        }
    }
}

/// `savePasted`: a retry with the same key gets the file the first call wrote, unchanged.
fn save_pasted(
    secrets: &Path,
    thread_id: &str,
    item: &str,
    value: &str,
) -> std::io::Result<PathBuf> {
    let dir = secrets.join("files");
    let file = dir.join(ref_name(secrets, thread_id, item)?);
    if file.exists() {
        return Ok(file);
    }
    write_secret_file(&dir, &file, value)?;
    Ok(file)
}

/// `writeSecretFile`: owner-only, written beside the target and renamed into place.
fn write_secret_file(dir: &Path, file: &Path, value: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let mut partial = file.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    match std::fs::remove_file(&partial) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)?
        .write_all(value.as_bytes())?;
    std::fs::rename(&partial, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_secret_keeps_its_first_file() {
        let dir = std::env::temp_dir().join(format!("t3-secret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("secret-request-salt.bin"), [1u8; 32]).unwrap();
        let first = save_pasted(&dir, "thread-1", "pasted\0ns\0k", "one").unwrap();
        let again = save_pasted(&dir, "thread-1", "pasted\0ns\0k", "two").unwrap();
        assert_eq!(first, again);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "one");
        // HMAC-SHA256 keyed by the salt's hex text, as Node's `refFor`.
        assert_eq!(
            first.file_name().unwrap(),
            "bdb10cdefd08e92dc46a9627ae267a2a"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
