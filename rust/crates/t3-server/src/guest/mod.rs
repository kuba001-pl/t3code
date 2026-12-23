//! `GuestShareService` (`apps/server/src/guest/GuestShareService.ts`): guest links. A share lives
//! in the thread projection; invites and session tokens are HMACs derived from the share id with
//! the `guest-share-signing-key` server secret, never stored, so closing, replacing or archiving
//! the share revokes every token. Guest routes also need T3 Connect to still serve the link's
//! hostname.

pub(crate) mod coalesce;
pub(crate) mod compact;
pub(crate) mod folding;
pub mod http;
pub(crate) mod paging;
mod uploads;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use base64::Engine;
use serde_json::{Value, json};

use crate::SharedState;
use crate::host::assets::signer::{self, BASE64URL};
use crate::orchestration::engine::CommitError;
use crate::orchestration::guest_share::{self, BUSY, FILES_BUSY, INACTIVE, USED};
use crate::orchestration::str_field;
use crate::orchestration::thread::{Bodies, Sketch, ThreadReadError, read_thread_sketch};

pub use uploads::Upload;
pub(crate) use uploads::{destination_host_path, image_sources};

const SIGNING_SECRET_NAME: &str = "guest-share-signing-key";
const SHARE_ID_BYTES: usize = 16;
const INVITE_SIGNATURE_BYTES: usize = 16;
pub const GUEST_SHARE_TTL_MS: i64 = 24 * 60 * 60 * 1000;
pub const GUEST_MESSAGE_MAX_LENGTH: usize = 4_000;
pub const GUEST_NAME_MAX_LENGTH: usize = 40;
const SHARED_THREAD_REPLIES_LIMIT: usize = 64;

/// `GuestShareAccessError["reason"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Invalid,
    Inactive,
    Used,
    Busy,
    StalePage,
    Unavailable,
    Rejected,
    Empty,
    TooManyFiles,
    TooLarge,
    UnsupportedFile,
    FilesBusy,
}

impl Access {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::Inactive => "inactive",
            Self::Used => "used",
            Self::Busy => "busy",
            Self::StalePage => "stale_page",
            Self::Unavailable => "unavailable",
            Self::Rejected => "rejected",
            Self::Empty => "empty",
            Self::TooManyFiles => "too_many_files",
            Self::TooLarge => "too_large",
            Self::UnsupportedFile => "unsupported_file",
            Self::FilesBusy => "files_busy",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Invalid => "This guest link is not valid.",
            Self::Inactive => INACTIVE,
            Self::Used => USED,
            Self::Busy => BUSY,
            Self::StalePage => "This page is for an older guest link. Reload it to continue.",
            Self::Unavailable => "This item is not available.",
            Self::Rejected => "The owner's server rejected this request.",
            Self::Empty => "Write a message or attach a file.",
            Self::TooManyFiles => "Attach up to 4 files to a message.",
            Self::TooLarge => "Attached files can total up to 10 MB per message.",
            Self::UnsupportedFile => {
                "This file cannot be attached. Images must be PNG, JPEG, GIF, or WebP."
            }
            Self::FilesBusy => FILES_BUSY,
        }
    }

    /// The HTTP status a guest route answers this with.
    pub fn status(self) -> u16 {
        match self {
            Self::Invalid | Self::Inactive | Self::Unavailable => 403,
            Self::Empty | Self::TooManyFiles | Self::TooLarge | Self::UnsupportedFile => 400,
            _ => 409,
        }
    }
}

/// `guestFailureReason`: a dispatch refusal a guest may be told about, or `rejected`.
fn failure_reason(error: &CommitError) -> Access {
    match error {
        CommitError::Refused(refusal) => match refusal.0.as_str() {
            INACTIVE => Access::Inactive,
            USED => Access::Used,
            BUSY => Access::Busy,
            FILES_BUSY => Access::FilesBusy,
            _ => Access::Rejected,
        },
        _ => Access::Rejected,
    }
}

fn signing_key(state: &SharedState) -> Vec<u8> {
    crate::secrets::SecretStore::new(state.config.secrets_dir())
        .get_or_create_random(SIGNING_SECRET_NAME, 32)
        .expect("guest share signing key")
}

/// A truncated HMAC keeps invite links short; 128 bits is still far beyond guessing range.
fn invite_signature(key: &[u8], share_id: &str) -> String {
    let full = signer::sign(key, &format!("guest-invite:{share_id}"));
    let bytes = BASE64URL.decode(full).unwrap_or_default();
    BASE64URL.encode(&bytes[..INVITE_SIGNATURE_BYTES.min(bytes.len())])
}

/// `timingSafeEqualBase64Url`: both canonical base64url and the same bytes.
fn base64url_equal(left: &str, right: &str) -> bool {
    let (Ok(l), Ok(r)) = (BASE64URL.decode(left), BASE64URL.decode(right)) else {
        return false;
    };
    BASE64URL.encode(&l) == left && BASE64URL.encode(&r) == right && l == r
}

fn split_token(token: &str) -> Option<(&str, &str)> {
    let mut parts = token.split('.');
    let payload = parts.next().filter(|p| !p.is_empty())?;
    let signature = parts.next().filter(|s| !s.is_empty())?;
    parts.next().is_none().then_some((payload, signature))
}

#[derive(Clone)]
struct Claims {
    thread_id: String,
    share_id: String,
}

fn sign_session(key: &[u8], claims: &Claims) -> String {
    let payload = signer::encode_payload(
        &json!({"kind": "session", "threadId": claims.thread_id, "shareId": claims.share_id})
            .to_string(),
    );
    let signature = signer::sign(key, &payload);
    format!("{payload}.{signature}")
}

fn is_trimmed_non_empty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty() && s.trim() == *s)
}

fn verify_session(key: &[u8], token: &str) -> Option<Claims> {
    let (payload, signature) = split_token(token)?;
    if !signer::verify(key, payload, signature) {
        return None;
    }
    let claims: Value = serde_json::from_str(&signer::decode_payload(payload)?).ok()?;
    (claims.get("kind") == Some(&json!("session"))).then_some(())?;
    Some(Claims {
        thread_id: is_trimmed_non_empty(&claims["threadId"])?.to_owned(),
        share_id: is_trimmed_non_empty(&claims["shareId"])?.to_owned(),
    })
}

/// The live share a token opens.
pub struct Authorized {
    pub thread: Value,
    pub share: Value,
}

fn sharing_enabled(state: &SharedState) -> bool {
    state.host.settings.get().get("guestSharingEnabled") == Some(&json!(true))
}

async fn load_thread(state: &SharedState, thread_id: &str) -> Option<Value> {
    let id = thread_id.to_owned();
    state
        .read(move |connection| {
            Ok(crate::orchestration::mutations::load_thread(connection, &id).ok())
        })
        .await
        .ok()
        .flatten()
}

fn is_null(value: &Value, key: &str) -> bool {
    value.get(key).is_none_or(Value::is_null)
}

/// `authorize`: the token against the live share: same id, not expired, Connect still serving it.
pub async fn authorize(
    state: &SharedState,
    token: &str,
    invite: bool,
) -> Result<Authorized, Access> {
    let key = signing_key(state);
    let claims = if invite {
        let Some((share_id, signature)) = split_token(token) else {
            return Err(Access::Invalid);
        };
        if !base64url_equal(signature, &invite_signature(&key, share_id)) {
            return Err(Access::Invalid);
        }
        let id = share_id.to_owned();
        let thread_id = state
            .read(move |connection| guest_share::find_share_thread_id(connection, &id))
            .await
            .map_err(|_| Access::Inactive)?;
        let Some(thread_id) = thread_id else {
            return Err(Access::Invalid);
        };
        Claims {
            thread_id,
            share_id: share_id.to_owned(),
        }
    } else {
        verify_session(&key, token).ok_or(Access::Invalid)?
    };
    let thread = load_thread(state, &claims.thread_id)
        .await
        .ok_or(Access::Inactive)?;
    let share = thread.get("guestShare").cloned().unwrap_or(Value::Null);
    let now = crate::time::now_ms();
    let expired = str_field(&share, "expiresAt")
        .and_then(crate::time::parse_iso)
        .is_some_and(|expires| now >= expires);
    if !sharing_enabled(state)
        || share.is_null()
        || str_field(&share, "id") != Some(claims.share_id.as_str())
        || !is_null(&thread, "archivedAt")
        || !is_null(&thread, "deletedAt")
        || expired
        || (!invite && is_null(&share, "guestName"))
        || crate::host::connect_tunnel::hostname().await.as_deref() != str_field(&share, "host")
    {
        return Err(Access::Inactive);
    }
    Ok(Authorized { thread, share })
}

fn command_id(label: &str) -> String {
    format!("server:guest-share:{label}:{}", uuid::Uuid::new_v4())
}

/// `guestShare.create`.
pub async fn create(state: &SharedState, thread_id: &str) -> Result<Value, &'static str> {
    if !sharing_enabled(state) {
        return Err("disabled");
    }
    let Some(host) = crate::host::connect_tunnel::hostname().await else {
        return Err("connect_unavailable");
    };
    let mut bytes = [0u8; SHARE_ID_BYTES];
    getrandom::fill(&mut bytes).expect("random bytes");
    let share_id = BASE64URL.encode(bytes);
    let expires_at = crate::time::format_iso(crate::time::now_ms() + GUEST_SHARE_TTL_MS);
    state
        .orchestrator
        .dispatch_server_json(json!({
            "type": "thread.guest-share.open",
            "commandId": command_id("open"),
            "threadId": thread_id,
            "shareId": share_id,
            "host": host,
            "expiresAt": expires_at,
        }))
        .await
        .map_err(|_| "thread_unavailable")?;
    let thread = load_thread(state, thread_id).await.ok_or("read_failed")?;
    let share = thread.get("guestShare").cloned().unwrap_or(Value::Null);
    if str_field(&share, "id") != Some(share_id.as_str()) {
        return Err("changed");
    }
    let credential = format!(
        "{share_id}.{}",
        invite_signature(&signing_key(state), &share_id)
    );
    Ok(json!({"url": format!("https://{host}/guest#{credential}"), "share": share}))
}

/// `redeem`: spends an invite and returns the session token and the share id.
pub async fn redeem(
    state: &SharedState,
    credential: &str,
    name: &str,
) -> Result<(String, String), Access> {
    let Authorized { thread, share } = authorize(state, credential, true).await?;
    let thread_id = str_field(&thread, "id").unwrap_or_default().to_owned();
    let share_id = str_field(&share, "id").unwrap_or_default().to_owned();
    state
        .orchestrator
        .dispatch_server_json(json!({
            "type": "thread.guest-share.redeem",
            "commandId": command_id("redeem"),
            "threadId": thread_id,
            "shareId": share_id,
            "guestName": name,
        }))
        .await
        .map_err(|error| failure_reason(&error))?;
    let token = sign_session(
        &signing_key(state),
        &Claims {
            thread_id,
            share_id: share_id.clone(),
        },
    );
    Ok((token, share_id))
}

/// `check`: succeeds while the session can still open its share.
pub async fn check(state: &SharedState, session: &str) -> Result<(), Access> {
    authorize(state, session, false).await.map(|_| ())
}

/// `submit`: stores the guest's files as the thread's attachments and records the message.
pub async fn submit(
    state: &SharedState,
    session: &str,
    share_id: &str,
    text: &str,
    uploads: &[Upload],
) -> Result<(), Access> {
    let Authorized { thread, share } = authorize(state, session, false).await?;
    if str_field(&share, "id") != Some(share_id) {
        return Err(Access::StalePage);
    }
    if text.is_empty() && uploads.is_empty() {
        return Err(Access::Empty);
    }
    let thread_id = str_field(&thread, "id").unwrap_or_default().to_owned();
    let (attachments, stored) =
        uploads::store(&state.config.attachments_dir(), &thread_id, uploads).await?;
    let mut command = json!({
        "type": "thread.guest-message.submit",
        "commandId": command_id("submit"),
        "threadId": thread_id,
        "shareId": share["id"],
        "guestMessageId": uuid::Uuid::new_v4().to_string(),
        "text": text,
    });
    if !attachments.is_empty() {
        command["attachments"] = Value::Array(attachments);
    }
    if let Err(error) = state.orchestrator.dispatch_server_json(command).await {
        uploads::remove(&stored);
        return Err(failure_reason(&error));
    }
    Ok(())
}

/// A guest sees that a file changed, never the text of the change.
pub fn without_file_text(item: &mut Value) {
    if item.get("type").and_then(Value::as_str) == Some("file_change")
        && let Some(object) = item.as_object_mut()
    {
        object.remove("diffStr");
        object.remove("oldStr");
        object.remove("newStr");
    }
}

/// `guestThreadModel`: the thread's model as the owner's composer labels it.
pub fn thread_model(selection: &Value, providers: &[Value]) -> Value {
    let instance = selection.get("instanceId");
    let slug = selection.get("model");
    let provider = providers
        .iter()
        .find(|p| instance.is_some() && p.get("instanceId") == instance);
    let model = provider
        .and_then(|p| p["models"].as_array())
        .and_then(|models| models.iter().find(|m| m.get("slug") == slug));
    let mut out = json!({
        "driver": provider.and_then(|p| p.get("driver")).cloned().unwrap_or(Value::Null),
        "name": model.and_then(|m| m.get("name")).or(slug).cloned().unwrap_or(Value::Null),
    });
    for key in ["shortName", "subProvider"] {
        if let Some(value) = model.and_then(|m| m.get(key)).filter(|v| !v.is_null()) {
            out[key] = value.clone();
        }
    }
    out
}

/// `guestShareView`: the share as its guest sees it, or `None` before the guest joined.
pub fn share_view(thread: &Value, model: &Value) -> Option<Value> {
    let share = thread.get("guestShare").filter(|s| !s.is_null())?;
    let guest_name = share.get("guestName").filter(|n| !n.is_null())?;
    Some(json!({
        "shareId": share["id"],
        "title": thread["title"],
        "guestName": guest_name,
        "expiresAt": share["expiresAt"],
        "messages": share["messages"],
        "model": model,
    }))
}

/// The image replies each share's guest stream sent, so a host image loads only while the
/// guest's page can show its reply. Keyed by share; past the limit, closed ones are dropped.
struct SentRecord {
    open_streams: usize,
    replies: HashMap<String, String>,
}

type SentRecords = Vec<(String, SentRecord)>;
static SENT: LazyLock<Mutex<SentRecords>> = LazyLock::new(|| Mutex::new(Vec::new()));

fn with_record<T>(share_id: &str, f: impl FnOnce(&mut SentRecord) -> T) -> T {
    let mut records = SENT.lock().expect("guest replies");
    if !records.iter().any(|(id, _)| id == share_id) {
        records.push((
            share_id.to_owned(),
            SentRecord {
                open_streams: 0,
                replies: HashMap::new(),
            },
        ));
        while records.len() > SHARED_THREAD_REPLIES_LIMIT {
            let Some(index) = records
                .iter()
                .position(|(id, record)| record.open_streams == 0 && id != share_id)
            else {
                break;
            };
            records.remove(index);
        }
    }
    let record = &mut records
        .iter_mut()
        .find(|(id, _)| id == share_id)
        .expect("record")
        .1;
    f(record)
}

fn shows_image_syntax(text: &str) -> bool {
    text.contains("![") || text.to_lowercase().contains("<img")
}

/// `rememberSent`.
pub fn remember_sent<'a>(share_id: &str, items: impl IntoIterator<Item = &'a Value>) {
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("assistant_message") {
            continue;
        }
        let key = format!(
            "{}\u{0}{}",
            str_field(item, "threadId").unwrap_or_default(),
            str_field(item, "id").unwrap_or_default()
        );
        let text = str_field(item, "text").unwrap_or_default();
        if shows_image_syntax(text) {
            with_record(share_id, |record| {
                record.replies.insert(key, text.to_owned());
            });
        } else {
            let mut records = SENT.lock().expect("guest replies");
            if let Some((_, record)) = records.iter_mut().find(|(id, _)| id == share_id) {
                record.replies.remove(&key);
            }
        }
    }
}

pub fn open_stream(share_id: &str) {
    with_record(share_id, |record| record.open_streams += 1);
}

pub fn close_stream(share_id: &str) {
    let mut records = SENT.lock().expect("guest replies");
    if let Some((_, record)) = records.iter_mut().find(|(id, _)| id == share_id) {
        record.open_streams = record.open_streams.saturating_sub(1);
    }
}

fn sent_replies(share_id: &str) -> Vec<String> {
    SENT.lock()
        .expect("guest replies")
        .iter()
        .find(|(id, _)| id == share_id)
        .map(|(_, record)| record.replies.values().cloned().collect())
        .unwrap_or_default()
}

/// `endsShareFor`: the event ends the share's stream.
pub fn ends_share(event: &Value, share_id: &str) -> bool {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if kind == "thread.archived" || kind == "thread.deleted" {
        return true;
    }
    thread_of(event).is_some_and(|thread| {
        thread
            .get("guestShare")
            .and_then(|s| s.get("id"))
            .and_then(Value::as_str)
            != Some(share_id)
    })
}

/// `threadOf`: the thread record an event carries, for the share and the view.
pub fn thread_of(event: &Value) -> Option<&Value> {
    matches!(
        event.get("type").and_then(Value::as_str),
        Some(
            "thread.guest-share-updated"
                | "thread.metadata-updated"
                | "thread.model-selection-updated"
                | "thread.provider-switched"
        )
    )
    .then(|| event.get("payload"))
    .flatten()
}

/// An item of the shared thread, read after the session check.
async fn thread_item(state: &SharedState, session: &str, item_id: &str) -> Result<Value, Access> {
    let authorized = authorize(state, session, false).await?;
    let thread_id = str_field(&authorized.thread, "id")
        .unwrap_or_default()
        .to_owned();
    let id = item_id.to_owned();
    state
        .read(move |connection| {
            use rusqlite::OptionalExtension;
            let payload: Option<String> = connection
                .query_row(
                    "SELECT payload_json FROM orchestration_v2_projection_turn_items
                     WHERE thread_id = ?1 AND turn_item_id = ?2",
                    [&thread_id, &id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(payload.and_then(|p| serde_json::from_str::<Value>(&p).ok()))
        })
        .await
        .map_err(|_| Access::Unavailable)?
        .ok_or(Access::Unavailable)
}

/// `item`: one item of the shared thread, as the owner's expanded row loads it, without diffs.
pub async fn item(state: &SharedState, session: &str, item_id: &str) -> Result<Value, Access> {
    let mut item = thread_item(state, session, item_id).await?;
    without_file_text(&mut item);
    // `projectTurnItemForDetail`: stored items carry no wire omission marks to drop.
    Ok(json!({"item": item}))
}

/// An older page of a thread, from the cursor its snapshot or last page gave. `None` when the
/// request opens a fold the cursor does not belong to.
pub(crate) async fn read_history_page(
    state: &SharedState,
    thread_id: &str,
    cursor: paging::Cursor,
    request: paging::PageRequest,
) -> Result<Option<Value>, ThreadReadError> {
    let read_id = thread_id.to_owned();
    state
        .read(move |connection| {
            let sketch = Sketch {
                window: None,
                fold: request.fold_read(),
            };
            let snapshot = match read_thread_sketch(connection, &read_id, sketch) {
                Ok(snapshot) => snapshot,
                Err(error) => return Ok(Err(error)),
            };
            let facts = if request.needs_facts() {
                folding::FoldFacts::of_timeline(connection, &snapshot.projection, snapshot.floor)?
            } else {
                folding::FoldFacts::default()
            };
            let rows = |key: &str| {
                snapshot.projection[key]
                    .as_array()
                    .map_or(&[][..], Vec::as_slice)
            };
            let bodies = Bodies::new(connection);
            let timeline = paging::Timeline {
                thread_id: &read_id,
                sequence: snapshot.snapshot_sequence,
                rows: rows("visibleTurnItems"),
                items: rows("turnItems"),
                subagents: rows("subagents"),
                messages: rows("messages"),
                facts: &facts,
                bodies: &bodies,
            };
            let page = paging::history_page(timeline, &cursor, &request);
            bodies.finish()?;
            Ok(Ok(page))
        })
        .await
        .map_err(ThreadReadError::from)
        .and_then(|inner| inner)
}

/// `None` when the page cannot be read or the cursor means nothing.
pub(crate) async fn history_page(
    state: &SharedState,
    thread_id: &str,
    cursor: &str,
) -> Option<Value> {
    let cursor = paging::decode_cursor(cursor)?;
    read_history_page(state, thread_id, cursor, paging::PageRequest::default())
        .await
        .ok()
        .flatten()
}

/// `history`: older turns of the shared thread, as the owner's client pages them from the
/// snapshot's `historyCursor`.
pub async fn history(
    state: &SharedState,
    session: &str,
    cursor: &str,
    compact_ids: bool,
) -> Result<Value, Access> {
    let Authorized { thread, share } = authorize(state, session, false).await?;
    let thread_id = str_field(&thread, "id").unwrap_or_default().to_owned();
    let mut page = history_page(state, &thread_id, cursor)
        .await
        .ok_or(Access::Unavailable)?;
    let share_id = str_field(&share, "id").unwrap_or_default();
    remember_sent(
        share_id,
        page["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|row| &row["item"]),
    );
    for row in page["items"].as_array_mut().into_iter().flatten() {
        without_file_text(&mut row["item"]);
    }
    if compact_ids {
        page["idTable"] = json!(true);
        page = compact::encode_id_table(page, None);
    }
    Ok(page)
}

/// `commandOutput`'s checks: the command item of the shared thread whose output the guest may
/// follow, with the share it was read under.
pub async fn command_item(
    state: &SharedState,
    session: &str,
    item_id: &str,
) -> Result<(Value, Value, Value), Access> {
    let item = thread_item(state, session, item_id).await?;
    if str_field(&item, "type") != Some("command_execution") {
        return Err(Access::Unavailable);
    }
    // A share that ends before the stream starts fails this check; one that ends after it ends
    // the stream.
    let Authorized { share, thread } = authorize(state, session, false).await?;
    Ok((item, share, thread))
}

/// `render`: the file of an HTML render in the shared thread, and its title.
pub async fn render(state: &SharedState, session: &str, item_id: &str) -> Result<PathBuf, Access> {
    let item = thread_item(state, session, item_id).await?;
    if str_field(&item, "type") != Some("dynamic_tool") {
        return Err(Access::Unavailable);
    }
    let tool = crate::orchestration::mcp_tools::resolve_t3_tool_among(
        str_field(&item, "toolName"),
        &["html_render"],
    );
    if tool.is_none() || item["output"]["isError"] == json!(true) {
        return Err(Access::Unavailable);
    }
    let render = &item["output"]["htmlRender"];
    let Some(attachment_id) = str_field(render, "attachmentId") else {
        return Err(Access::Unavailable);
    };
    let thread_id = str_field(&item, "threadId").unwrap_or_default();
    if crate::host::assets::store::thread_segment(attachment_id)
        != crate::host::assets::store::safe_thread_segment(thread_id)
    {
        return Err(Access::Unavailable);
    }
    crate::host::assets::store::resolve_by_id(&state.config.attachments_dir(), attachment_id)
        .ok_or(Access::Unavailable)
}

/// `attachment`: a file in the shared thread or one of the share's messages, never a dismissed
/// one's.
pub async fn attachment(
    state: &SharedState,
    session: &str,
    attachment_id: &str,
) -> Result<(PathBuf, Value), Access> {
    let Authorized { thread, share } = authorize(state, session, false).await?;
    let from_share = share["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| str_field(m, "status") != Some("dismissed"))
        .flat_map(|m| m["attachments"].as_array().cloned().unwrap_or_default())
        .find(|a| str_field(a, "id") == Some(attachment_id));
    let found = match from_share {
        Some(found) => Some(found),
        None => {
            let thread_id = str_field(&thread, "id").unwrap_or_default().to_owned();
            let id = attachment_id.to_owned();
            state
                .read(move |connection| {
                    let mut statement = connection.prepare(
                        "SELECT payload_json FROM orchestration_v2_projection_messages
                         WHERE thread_id = ?1",
                    )?;
                    let messages: Vec<Value> = statement
                        .query_map([&thread_id], |row| row.get::<_, String>(0))?
                        .filter_map(Result::ok)
                        .filter_map(|p| serde_json::from_str::<Value>(&p).ok())
                        .collect();
                    Ok(messages.iter().find_map(|message| {
                        message["attachments"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .find(|a| str_field(a, "id") == Some(id.as_str()))
                            .cloned()
                    }))
                })
                .await
                .map_err(|_| Access::Unavailable)?
        }
    };
    let found = found.ok_or(Access::Unavailable)?;
    let path = uploads::attachment_path(&state.config.attachments_dir(), &found)
        .ok_or(Access::Unavailable)?;
    if !path.exists() {
        return Err(Access::Unavailable);
    }
    Ok((path, found))
}

/// `media`: an image on the host that an agent reply the guest sees shows, and its type.
pub async fn media(
    state: &SharedState,
    session: &str,
    path: &str,
) -> Result<(PathBuf, &'static str), Access> {
    let Authorized { share, .. } = authorize(state, session, false).await?;
    let mime = uploads::host_image_type(path).ok_or(Access::Unavailable)?;
    let share_id = str_field(&share, "id").unwrap_or_default();
    let shown = sent_replies(share_id).iter().any(|text| {
        shows_image_syntax(text)
            && image_sources(text)
                .iter()
                .any(|source| destination_host_path(source).as_deref() == Some(path))
    });
    if !shown {
        return Err(Access::Unavailable);
    }
    let header = uploads::read_header(std::path::Path::new(path)).ok_or(Access::Unavailable)?;
    if !uploads::matches_image_signature(mime, &header) {
        return Err(Access::Unavailable);
    }
    Ok((PathBuf::from(path), mime))
}
