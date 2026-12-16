//! `AttachmentClaims` (`orchestration-v2/AttachmentClaims.ts`): pending uploads a send names are
//! copied to thread-owned ids before the message is dispatched.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{mime, store};
use crate::workspace::paths;

const MAX_ATTACHMENTS: usize = 100;
const MAX_TOTAL_IMAGE_BYTES: u64 = 80 * 1024 * 1024;
const SUPPORTED_IMAGE_MIME_TYPES: &[&str] = &["image/gif", "image/jpeg", "image/png", "image/webp"];

/// Copies made for one send: the attachments as sent and the files written for them.
pub struct Claimed {
    pub attachments: Vec<Value>,
    pub paths: Vec<PathBuf>,
}

/// `attachmentIsPendingUpload`.
pub fn is_pending_upload(attachment: &Value) -> bool {
    attachment["id"]
        .as_str()
        .and_then(store::thread_segment)
        .is_some_and(|segment| segment == store::PENDING_SEGMENT)
}

/// `getProviderAttachmentLimitError`.
pub fn limit_error(attachments: &[Value]) -> Option<String> {
    if attachments.len() > MAX_ATTACHMENTS {
        return Some(format!(
            "You can attach up to {MAX_ATTACHMENTS} files per message or question response."
        ));
    }
    let image_bytes: u64 = attachments
        .iter()
        .filter(|a| {
            a["type"] == "image"
                || SUPPORTED_IMAGE_MIME_TYPES.contains(
                    &a["mimeType"]
                        .as_str()
                        .unwrap_or_default()
                        .to_lowercase()
                        .as_str(),
                )
        })
        .map(|a| a["sizeBytes"].as_u64().unwrap_or(0))
        .sum();
    (image_bytes > MAX_TOTAL_IMAGE_BYTES).then(|| {
        "Images can total up to 80 MiB per message or question response. Use smaller images or send fewer at once.".to_owned()
    })
}

/// `attachmentRelativePath`.
fn relative_path(attachment: &Value) -> Option<String> {
    let id = attachment["id"].as_str()?;
    let name = attachment["name"].as_str().unwrap_or_default();
    match attachment["type"].as_str()? {
        "image" => Some(format!(
            "{id}{}",
            mime::infer_image_extension(
                attachment["mimeType"].as_str().unwrap_or_default(),
                Some(name)
            )
        )),
        "file" => Some(format!("{id}{}", store::attachment_file_extension(name))),
        _ => None,
    }
}

/// `resolveAttachmentPath`.
pub fn resolve_path(dir: &Path, attachment: &Value) -> Option<PathBuf> {
    store::resolve_relative(dir, &relative_path(attachment)?)
}

/// `planAttachmentClaim`: the thread-owned id and paths for a pending upload.
fn plan(dir: &Path, thread_id: &str, id: &str) -> Result<(String, PathBuf, PathBuf), &'static str> {
    let segment = store::thread_segment(id);
    if segment.is_none() {
        return Err("invalid attachment id");
    }
    let Some(thread_segment) = store::safe_thread_segment(thread_id) else {
        return Err("invalid thread id");
    };
    if segment.as_deref() != Some(store::PENDING_SEGMENT) {
        return Err("attachment must be a pending upload");
    }
    let Some(current) = store::resolve_by_id(dir, id) else {
        return Err("attachment not found (removed or expired)");
    };
    let extension = store::file_extension(id);
    let suffix = match extension.as_deref() {
        Some(extension) => format!("-{extension}"),
        None => String::new(),
    };
    let final_id = format!("{thread_segment}-{}{suffix}", uuid::Uuid::new_v4());
    let current_extension = paths::extname(&current.to_string_lossy());
    let Some(final_path) = store::resolve_relative(dir, &format!("{final_id}{current_extension}"))
    else {
        return Err("failed to resolve attachment path");
    };
    Ok((final_id, current, final_path))
}

/// `releaseClaimedAttachments`: removes copies a send did not keep, and their extracts.
pub fn release(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
        let mut extract = path.as_os_str().to_owned();
        extract.push(".txt");
        let _ = std::fs::remove_file(PathBuf::from(extract));
    }
}

/// `claimPendingAttachments`.
pub fn claim_pending(
    dir: &Path,
    thread_id: &str,
    attachments: &[Value],
) -> Result<Claimed, String> {
    if let Some(error) = limit_error(attachments) {
        return Err(error);
    }
    let mut ids: Vec<&str> = attachments
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() != attachments.len() {
        return Err("Duplicate attachment ids are not allowed.".into());
    }
    if !attachments.iter().any(is_pending_upload) {
        return Ok(Claimed {
            attachments: attachments.to_vec(),
            paths: Vec::new(),
        });
    }
    let mut claimed = Claimed {
        attachments: Vec::new(),
        paths: Vec::new(),
    };
    for attachment in attachments {
        match claim_one(dir, thread_id, attachment, &mut claimed.paths) {
            Ok(normalized) => claimed.attachments.push(normalized),
            Err(error) => {
                release(&claimed.paths);
                return Err(error);
            }
        }
    }
    Ok(claimed)
}

fn claim_one(
    dir: &Path,
    thread_id: &str,
    attachment: &Value,
    written: &mut Vec<PathBuf>,
) -> Result<Value, String> {
    if !is_pending_upload(attachment) {
        return Ok(attachment.clone());
    }
    let name = attachment["name"].as_str().unwrap_or_default();
    let cannot = |reason: &str| format!("Attachment '{name}' cannot be sent: {reason}.");
    let id = attachment["id"].as_str().unwrap_or_default();
    let (final_id, current, final_path) = plan(dir, thread_id, id).map_err(cannot)?;
    let size = std::fs::metadata(&current)
        .map_err(|_| cannot("attachment not found"))?
        .len();
    if Some(size) != attachment["sizeBytes"].as_u64() {
        return Err(cannot("stored size does not match"));
    }
    let mime_type = attachment["mimeType"].as_str().unwrap_or_default();
    let mut normalized = attachment.clone();
    normalized["id"] = json!(final_id);
    if attachment["type"] == "file"
        && mime::is_svg_attachment(name, mime_type)
        && !name.to_lowercase().ends_with(".svg")
    {
        normalized["name"] = json!(format!("{name}.svg"));
    }
    normalized["mimeType"] = json!(mime_type.to_lowercase());
    if resolve_path(dir, &normalized).as_ref() != Some(&final_path) {
        return Err(cannot("attachment type does not match the upload"));
    }
    std::fs::copy(&current, &final_path)
        .map_err(|_| format!("Failed to claim attachment '{name}' for this thread."))?;
    written.push(final_path.clone());
    let mut sidecar = current.as_os_str().to_owned();
    sidecar.push(".txt");
    let sidecar = PathBuf::from(sidecar);
    if sidecar.exists() {
        let mut extract = final_path.as_os_str().to_owned();
        extract.push(".txt");
        let extract = PathBuf::from(extract);
        if std::fs::copy(&sidecar, &extract).is_ok() {
            written.push(extract);
        } else {
            let _ = std::fs::remove_file(&extract);
        }
    }
    Ok(normalized)
}
