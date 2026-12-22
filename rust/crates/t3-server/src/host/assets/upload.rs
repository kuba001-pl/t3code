//! Signed attachment uploads (`apps/server/src/assets/AttachmentUpload.ts`): a pending id and a
//! short-lived URL, then a body of exactly the signed size, published without replacement.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Instant, SystemTime};

use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{mime, resolve, signer, store};
use crate::SharedState;

pub const UPLOAD_ROUTE_PREFIX: &str = "/api/attachments/upload";
pub const UPLOAD_URL_TTL_MS: i64 = 10 * 60_000;
/// `PROVIDER_SEND_TURN_MAX_FILE_BYTES`: larger uploads only on a direct route.
pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// `PROVIDER_SEND_TURN_MAX_DIRECT_FILE_BYTES`.
pub const MAX_DIRECT_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
const LARGE_UPLOAD_RESERVE_BYTES: u64 = 1024 * 1024 * 1024;

static LAST_SWEEP: LazyLock<Mutex<HashMap<PathBuf, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// Disk room held for the large uploads in progress, by directory.
static CLAIMED: LazyLock<Mutex<HashMap<PathBuf, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Decoded upload claims.
pub struct UploadClaims {
    pub file: bool,
    pub attachment_id: String,
    pub name: String,
    pub mime_type: String,
    pub size_bytes: u64,
}

/// `issueAttachmentUploadUrl`; `input` is the decoded `AttachmentCreateUploadUrlInput`.
pub fn issue(state: &SharedState, input: &Value, now: i64) -> Result<Value, Value> {
    let dir = state.config.attachments_dir();
    let due = {
        let mut sweeps = LAST_SWEEP.lock().expect("sweeps");
        let due = sweeps
            .get(&dir)
            .is_none_or(|last| last.elapsed() >= SWEEP_INTERVAL);
        if due {
            sweeps.insert(dir.clone(), Instant::now());
        }
        due
    };
    if due {
        store::sweep_stale_pending(&dir, SystemTime::now());
    }
    let file = input.get("type").and_then(Value::as_str) == Some("file");
    let name = input["name"].as_str().unwrap_or_default();
    let mime_type = input["mimeType"].as_str().unwrap_or_default();
    let name = if file
        && mime::is_svg_attachment(name, mime_type)
        && !name.to_lowercase().ends_with(".svg")
    {
        format!("{name}.svg")
    } else {
        name.to_owned()
    };
    let extension = file.then(|| store::attachment_file_extension(&name));
    let attachment_id = store::create_pending_id(extension.as_deref());
    let expires_at = now + UPLOAD_URL_TTL_MS;
    let claims = json!({
        "version": 1,
        "kind": "attachment-upload",
        "type": if file { "file" } else { "image" },
        "attachmentId": attachment_id,
        "name": name,
        "mimeType": mime_type,
        "sizeBytes": input["sizeBytes"],
        "expiresAt": expires_at,
    });
    let key = signer::load_key(&state.config.secrets_dir()).map_err(|error| {
        json!({
            "_tag": "AttachmentUploadSigningKeyError",
            "cause": crate::workspace::wire::io_defect(&error, "open", &state.config.secrets_dir().to_string_lossy()),
        })
    })?;
    let encoded = signer::encode_payload(&serde_json::to_string(&claims).expect("json"));
    let signature = signer::sign(&key, &encoded);
    Ok(json!({
        "attachmentId": attachment_id,
        "relativeUrl": format!("{UPLOAD_ROUTE_PREFIX}/{encoded}.{signature}"),
        "expiresAt": expires_at,
    }))
}

/// `validateAttachmentUploadToken`: exactly `payload.signature`, signed and unexpired.
pub fn validate(state: &SharedState, token: &str, now: i64) -> Option<UploadClaims> {
    if token.split('.').count() != 2 {
        return None;
    }
    let key = signer::load_key(&state.config.secrets_dir()).ok()?;
    let claims = resolve::verified_claims(&key, token)?;
    if claims.get("kind")?.as_str()? != "attachment-upload"
        || claims["expiresAt"].as_f64()? <= now as f64
    {
        return None;
    }
    let file = match claims.get("type").and_then(Value::as_str) {
        None | Some("image") => false,
        Some("file") => true,
        Some(_) => return None,
    };
    Some(UploadClaims {
        file,
        attachment_id: claims.get("attachmentId")?.as_str()?.to_owned(),
        name: claims.get("name")?.as_str()?.to_owned(),
        mime_type: claims.get("mimeType")?.as_str()?.to_owned(),
        size_bytes: claims.get("sizeBytes")?.as_f64().filter(|n| *n >= 0.0)? as u64,
    })
}

/// A failed upload's status and plain-text detail.
pub type Refusal = (u16, String);

/// Holds disk room for a large upload: its size twice (a send copies it), plus a reserve.
struct Reservation {
    dir: PathBuf,
    bytes: u64,
}

impl Reservation {
    fn take(dir: &Path, size: u64) -> Option<Self> {
        let free = rustix::fs::statvfs(dir)
            .map(|disk| disk.f_bavail.saturating_mul(disk.f_frsize))
            .unwrap_or(u64::MAX);
        let mut claimed = CLAIMED.lock().expect("upload claims");
        let held = claimed.entry(dir.to_path_buf()).or_insert(0);
        let bytes = size * 2;
        if free
            < LARGE_UPLOAD_RESERVE_BYTES
                .saturating_add(*held)
                .saturating_add(bytes)
        {
            return None;
        }
        *held += bytes;
        Some(Self {
            dir: dir.to_path_buf(),
            bytes,
        })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(held) = CLAIMED.lock().expect("upload claims").get_mut(&self.dir) {
            *held = held.saturating_sub(self.bytes);
        }
    }
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(store::hex(&hasher.finalize()))
}

fn copy_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    std::io::copy(&mut std::fs::File::open(from)?, &mut target).map(|_| ())
}

/// `storeAttachmentUpload`: the body goes to a private `.part` file, then is hard-linked into
/// place so an existing upload is never replaced. The `.part` file is always removed.
pub async fn store_upload(
    state: &SharedState,
    claims: &UploadClaims,
    body: axum::body::Body,
) -> Result<(), Refusal> {
    let internal = || (500, "Failed to persist upload.".to_owned());
    let dir = state.config.attachments_dir();
    let extension = if claims.file {
        store::attachment_file_extension(&claims.name)
    } else {
        mime::infer_image_extension(&claims.mime_type, Some(&claims.name))
    };
    let relative = format!("{}{extension}", claims.attachment_id);
    let final_path = store::resolve_relative(&dir, &relative);
    let part_path =
        store::resolve_relative(&dir, &format!("{relative}.{}.part", uuid::Uuid::new_v4()));
    let (Some(final_path), Some(part_path)) = (final_path, part_path) else {
        return Err((500, "Failed to resolve attachment path.".into()));
    };
    let result = async {
        let directory = final_path
            .parent()
            .expect("inside the attachments folder")
            .to_path_buf();
        std::fs::create_dir_all(&directory).map_err(|_| internal())?;
        let _reservation = if claims.size_bytes > MAX_FILE_BYTES {
            Some(
                Reservation::take(&directory, claims.size_bytes)
                    .ok_or((507, "Not enough disk space for this file.".to_owned()))?,
            )
        } else {
            None
        };
        let mut part = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)
            .map_err(|_| internal())?;
        let mut received: u64 = 0;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| internal())?;
            received += chunk.len() as u64;
            if received > claims.size_bytes {
                break;
            }
            part.write_all(&chunk).map_err(|_| internal())?;
        }
        drop(part);
        if received != claims.size_bytes {
            return Err((
                400,
                format!("Body was {received} bytes, expected {}.", claims.size_bytes),
            ));
        }
        let published = match std::fs::hard_link(&part_path, &final_path) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
            // Hard links can be unavailable (some network file systems): copy exclusively.
            Err(_) => match copy_exclusive(&part_path, &final_path) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(_) => return Err(internal()),
            },
        };
        if !published {
            let existing = std::fs::metadata(&final_path).map_err(|_| internal())?;
            if existing.len() != received
                || sha256_file(&part_path).map_err(|_| internal())?
                    != sha256_file(&final_path).map_err(|_| internal())?
            {
                return Err((409, "Attachment already uploaded.".into()));
            }
        }
        crate::provider::document_text::ensure(&final_path).await;
        Ok(())
    }
    .await;
    let _ = std::fs::remove_file(&part_path);
    result
}

/// `deletePendingAttachment`: only pending uploads, never a sent attachment.
pub fn delete_pending(state: &SharedState, attachment_id: &str) {
    if store::thread_segment(attachment_id).as_deref() != Some(store::PENDING_SEGMENT) {
        return;
    }
    let Some(path) = store::resolve_by_id(&state.config.attachments_dir(), attachment_id) else {
        return;
    };
    let _ = std::fs::remove_file(&path);
    let mut extract = path.into_os_string();
    extract.push(".txt");
    let _ = std::fs::remove_file(extract);
}
