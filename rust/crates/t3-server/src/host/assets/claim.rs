//! Claiming uploaded attachments for a thread (`orchestration-v2/AttachmentClaims.ts`,
//! `attachmentStore.planAttachmentClaim`): a pending upload is copied to the thread's own id
//! before the command that names it is dispatched, and the copies a command did not keep are
//! removed again.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::{mime, store};
use crate::provider::attachments::{extracted_text_path, quote, resolve_path};
use crate::workspace::paths;

const MAX_ATTACHMENTS: usize = 100;
const MAX_TOTAL_IMAGE_BYTES: u64 = 80 * 1024 * 1024;
const NATIVE_IMAGE_MIME_TYPES: &[&str] = &["image/gif", "image/jpeg", "image/png", "image/webp"];

/// `AttachmentClaimError`'s message.
#[derive(Debug)]
pub struct ClaimError(pub String);

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `getProviderAttachmentLimitError`.
pub fn validate_limits(attachments: &[Value]) -> Result<(), ClaimError> {
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(ClaimError(format!(
            "You can attach up to {MAX_ATTACHMENTS} files per message or question response."
        )));
    }
    let image_bytes: u64 = attachments
        .iter()
        .filter(|attachment| {
            field(attachment, "type") == "image"
                || NATIVE_IMAGE_MIME_TYPES
                    .contains(&field(attachment, "mimeType").to_lowercase().as_str())
        })
        .map(|attachment| attachment["sizeBytes"].as_u64().unwrap_or(0))
        .sum();
    if image_bytes > MAX_TOTAL_IMAGE_BYTES {
        return Err(ClaimError("Images can total up to 80 MiB per message or question response. Use smaller images or send fewer at once.".into()));
    }
    Ok(())
}

/// `attachmentIsPendingUpload`.
pub fn is_pending(attachment: &Value) -> bool {
    store::thread_segment(field(attachment, "id")).as_deref() == Some(store::PENDING_SEGMENT)
}

/// Attachments as a command carries them, and the files copied for them.
pub struct Claimed {
    pub attachments: Vec<Value>,
    pub claimed_paths: Vec<PathBuf>,
}

/// `planAttachmentClaim`: `(finalId, currentPath, finalPath)` or the reason it cannot be claimed.
fn plan(dir: &Path, thread_id: &str, id: &str) -> Result<(String, PathBuf, PathBuf), &'static str> {
    let segment = store::thread_segment(id);
    if store::attachment_uuid(id).is_none() || segment.is_none() {
        return Err("invalid attachment id");
    }
    if store::safe_thread_segment(thread_id).is_none() {
        return Err("invalid thread id");
    }
    if segment.as_deref() != Some(store::PENDING_SEGMENT) {
        return Err("attachment must be a pending upload");
    }
    let current =
        store::resolve_by_id(dir, id).ok_or("attachment not found (removed or expired)")?;
    let extension = store::file_extension(id);
    let final_id = store::create_id(thread_id, extension.as_deref())
        .ok_or("failed to create attachment id")?;
    let final_path = store::resolve_relative(
        dir,
        &format!("{final_id}{}", paths::extname(&current.to_string_lossy())),
    )
    .ok_or("failed to resolve attachment path")?;
    Ok((final_id, current, final_path))
}

/// `releaseClaimedAttachments`: each copy and its text extract.
pub fn release(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
        let mut extract = path.clone().into_os_string();
        extract.push(".txt");
        let _ = std::fs::remove_file(PathBuf::from(extract));
    }
}

/// `releaseUnusedClaims`: the copies none of the accepted attachments points at.
pub fn release_unused(dir: &Path, claimed: &[PathBuf], accepted: &[Value]) {
    if claimed.is_empty() {
        return;
    }
    let retained: Vec<PathBuf> = accepted
        .iter()
        .filter_map(|attachment| resolve_path(dir, attachment))
        .flat_map(|path| {
            let mut extract = path.clone().into_os_string();
            extract.push(".txt");
            [path, PathBuf::from(extract)]
        })
        .collect();
    let unused: Vec<PathBuf> = claimed
        .iter()
        .filter(|path| !retained.contains(path))
        .cloned()
        .collect();
    release(&unused);
}

/// `claimPendingAttachments`: copies each pending upload (and its text extract) under the
/// thread's own id; on any failure the copies made so far are removed.
pub fn claim_pending(
    dir: &Path,
    thread_id: &str,
    attachments: &[Value],
) -> Result<Claimed, ClaimError> {
    validate_limits(attachments)?;
    let mut seen = std::collections::HashSet::new();
    if !attachments
        .iter()
        .all(|attachment| seen.insert(field(attachment, "id")))
    {
        return Err(ClaimError(
            "Duplicate attachment ids are not allowed.".into(),
        ));
    }
    if !attachments.iter().any(is_pending) {
        return Ok(Claimed {
            attachments: attachments.to_vec(),
            claimed_paths: Vec::new(),
        });
    }
    let mut claimed_paths = Vec::new();
    let mut out = Vec::new();
    for attachment in attachments {
        match claim_one(dir, thread_id, attachment, &mut claimed_paths) {
            Ok(claimed) => out.push(claimed),
            Err(error) => {
                release(&claimed_paths);
                return Err(error);
            }
        }
    }
    Ok(Claimed {
        attachments: out,
        claimed_paths,
    })
}

fn claim_one(
    dir: &Path,
    thread_id: &str,
    attachment: &Value,
    claimed_paths: &mut Vec<PathBuf>,
) -> Result<Value, ClaimError> {
    if !is_pending(attachment) {
        return Ok(attachment.clone());
    }
    let name = field(attachment, "name");
    let refused =
        |reason: &str| ClaimError(format!("Attachment '{name}' cannot be sent: {reason}."));
    let (final_id, current, final_path) =
        plan(dir, thread_id, field(attachment, "id")).map_err(refused)?;
    let size = std::fs::metadata(&current)
        .map_err(|_| refused("attachment not found"))?
        .len();
    // A file past the usual cap carries its real size in `fullSizeBytes` on the wire.
    let expected = attachment
        .get("fullSizeBytes")
        .unwrap_or(&attachment["sizeBytes"])
        .as_u64();
    if Some(size) != expected {
        return Err(refused("stored size does not match"));
    }
    let mut normalized: Map<String, Value> = attachment.as_object().cloned().unwrap_or_default();
    normalized.insert("id".into(), json!(final_id));
    let mime_type = field(attachment, "mimeType");
    let file = field(attachment, "type") == "file";
    let svg_name =
        file && mime::is_svg_attachment(name, mime_type) && !name.to_lowercase().ends_with(".svg");
    normalized.insert(
        "name".into(),
        json!(if svg_name {
            format!("{name}.svg")
        } else {
            name.to_owned()
        }),
    );
    normalized.insert("mimeType".into(), json!(mime_type.to_lowercase()));
    let normalized = Value::Object(normalized);
    if resolve_path(dir, &normalized).as_ref() != Some(&final_path) {
        return Err(refused("attachment type does not match the upload"));
    }
    std::fs::copy(&current, &final_path).map_err(|_| {
        ClaimError(format!(
            "Failed to claim attachment '{name}' for this thread."
        ))
    })?;
    claimed_paths.push(final_path.clone());
    let mut sidecar = current.into_os_string();
    sidecar.push(".txt");
    let sidecar = PathBuf::from(sidecar);
    if sidecar.exists() {
        let mut target = final_path.into_os_string();
        target.push(".txt");
        let target = PathBuf::from(target);
        if std::fs::copy(&sidecar, &target).is_ok() {
            claimed_paths.push(target);
        } else {
            let _ = std::fs::remove_file(&target);
        }
    }
    Ok(normalized)
}

/// Claimed documents whose upload had no text extract get one now (`documents.ensure`); the
/// extract joins the claimed paths so a refused command removes it too.
pub async fn ensure_extracts(claimed_paths: &mut Vec<PathBuf>) {
    let documents: Vec<PathBuf> = claimed_paths
        .iter()
        .filter(|path| {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(".txt");
            !claimed_paths.contains(&PathBuf::from(sidecar))
        })
        .cloned()
        .collect();
    for path in documents {
        if let Some(extract) = crate::provider::document_text::ensure(&path).await
            && !claimed_paths.contains(&extract)
        {
            claimed_paths.push(extract);
        }
    }
}

/// `remapComposerContextAttachments`: context records follow their attachments' new ids.
pub fn remap_context(context: &mut Value, before: &[Value], after: &[Value]) {
    let Some(records) = context.get_mut("records").and_then(Value::as_array_mut) else {
        return;
    };
    for record in records {
        let kind = field(record, "kind");
        if kind != "image" && kind != "file" {
            continue;
        }
        let Some(id) = record.get("attachmentId").and_then(Value::as_str) else {
            continue;
        };
        let mapped = before.iter().zip(after).find_map(|(old, new)| {
            (old.get("id").and_then(Value::as_str) == Some(id)).then(|| new["id"].clone())
        });
        if let Some(mapped) = mapped {
            record["attachmentId"] = mapped;
        }
    }
}

/// `appendUserInputAttachmentPaths`: each question's answer gains its files' saved paths.
pub fn append_answer_paths(
    dir: &Path,
    answers: &Value,
    by_question: &Map<String, Value>,
) -> Result<Value, ClaimError> {
    let mut answers = answers.as_object().cloned().unwrap_or_default();
    for (question, attachments) in by_question {
        let attachments = attachments.as_array().cloned().unwrap_or_default();
        if attachments.is_empty() {
            continue;
        }
        let mut references = Vec::new();
        for attachment in &attachments {
            let name = field(attachment, "name");
            let path = resolve_path(dir, attachment)
                .filter(|path| path.exists())
                .ok_or_else(|| {
                    ClaimError(format!(
                        "Attachment '{name}' is no longer available. Attach it again."
                    ))
                })?;
            let extracted = extracted_text_path(&path)
                .map(|extract| {
                    format!(
                        " (text extracted to: {})",
                        quote(&extract.to_string_lossy())
                    )
                })
                .unwrap_or_default();
            references.push(format!(
                "Attached {} {}: {}{extracted}",
                field(attachment, "type"),
                quote(name),
                quote(&path.to_string_lossy())
            ));
        }
        let text = references.join("\n");
        let next = match answers.get(question) {
            Some(Value::Array(list)) => {
                let mut list = list.clone();
                list.push(json!(text));
                Value::Array(list)
            }
            Some(Value::String(answer)) if !answer.is_empty() => {
                json!(format!("{answer}\n\n{text}"))
            }
            _ => json!(text),
        };
        answers.insert(question.clone(), next);
    }
    Ok(Value::Object(answers))
}

/// Reads one projection payload column with a query and one parameter list.
async fn read_payloads(
    state: &crate::SharedState,
    sql: &'static str,
    params: Vec<String>,
) -> Vec<Value> {
    state
        .orchestrator
        .engine
        .read(move |connection| {
            let mut statement = connection.prepare(sql)?;
            let rows = statement
                .query_map(rusqlite::params_from_iter(params.iter()), |row| {
                    row.get::<_, String>(0)
                })?
                .filter_map(Result::ok)
                .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
                .collect();
            Ok(rows)
        })
        .await
        .unwrap_or_default()
}

/// `ThreadMessageIntake.dispatchCommand` before dispatch: pending uploads a `message.dispatch`,
/// an attachment-changing `queued-run.edit` or a `runtime-request.respond` names are claimed
/// for the thread, and the command goes on with the claimed attachments.
pub async fn prepare_command(
    state: &crate::SharedState,
    command: &mut Value,
) -> Result<Vec<PathBuf>, ClaimError> {
    let dir = state.config.attachments_dir();
    let thread_id = field(command, "threadId").to_owned();
    let kind = field(command, "type").to_owned();
    if kind == "runtime-request.respond" {
        let Some(by_question) = command
            .get("attachmentsByQuestionId")
            .and_then(Value::as_object)
            .cloned()
        else {
            return Ok(Vec::new());
        };
        let all: Vec<Value> = by_question
            .values()
            .filter_map(Value::as_array)
            .flatten()
            .cloned()
            .collect();
        validate_limits(&all)?;
        let mut claimed_paths = Vec::new();
        let mut claimed_by_question = Map::new();
        for (question, attachments) in &by_question {
            let attachments = attachments.as_array().cloned().unwrap_or_default();
            match claim_pending(&dir, &thread_id, &attachments) {
                Ok(claimed) => {
                    claimed_paths.extend(claimed.claimed_paths);
                    claimed_by_question.insert(question.clone(), json!(claimed.attachments));
                }
                Err(error) => {
                    release(&claimed_paths);
                    return Err(error);
                }
            }
        }
        ensure_extracts(&mut claimed_paths).await;
        let request_id = field(command, "requestId").to_owned();
        let requests = read_payloads(
            state,
            "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
             WHERE thread_id = ?1 AND status = 'pending' AND runtime_request_id = ?2",
            vec![thread_id, request_id],
        )
        .await;
        let by_message = requests
            .first()
            .is_some_and(|request| request["responseCapability"]["type"] == "message");
        let answers = command.get("answers").cloned().unwrap_or_else(|| json!({}));
        let answers = if by_message {
            answers
        } else {
            // `appendUserInputAttachmentPaths` names each document's text extract.
            for attachment in claimed_by_question
                .values()
                .filter_map(Value::as_array)
                .flatten()
            {
                if let Some(path) = resolve_path(&dir, attachment).filter(|path| path.exists()) {
                    crate::provider::document_text::ensure(&path).await;
                }
            }
            match append_answer_paths(&dir, &answers, &claimed_by_question) {
                Ok(answers) => answers,
                Err(error) => {
                    release(&claimed_paths);
                    return Err(error);
                }
            }
        };
        command["answers"] = answers;
        command["attachmentsByQuestionId"] = Value::Object(claimed_by_question);
        return Ok(claimed_paths);
    }
    let edits_attachments = kind == "queued-run.edit" && command.get("attachments").is_some();
    if kind != "message.dispatch" && !edits_attachments {
        return Ok(Vec::new());
    }
    let before: Vec<Value> = command
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if edits_attachments {
        let command_id = field(command, "commandId").to_owned();
        let accepted = state
            .orchestrator
            .engine
            .read(move |connection| {
                connection
                    .prepare("SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1")?
                    .exists([command_id])
            })
            .await
            .unwrap_or(false);
        // A stale view can keep a file that another client's edit dropped and deleted.
        if !accepted {
            for attachment in before.iter().filter(|attachment| !is_pending(attachment)) {
                if resolve_path(&dir, attachment).is_some_and(|path| !path.exists()) {
                    return Err(ClaimError(format!(
                        "Attachment '{}' cannot be sent: attachment not found.",
                        field(attachment, "name")
                    )));
                }
            }
        }
    }
    let mut claimed = claim_pending(&dir, &thread_id, &before)?;
    ensure_extracts(&mut claimed.claimed_paths).await;
    if command.get("attachments").is_some() || kind == "message.dispatch" {
        command["attachments"] = json!(claimed.attachments);
    }
    if let Some(context) = command
        .get_mut("context")
        .filter(|context| context.is_object())
    {
        remap_context(context, &before, &claimed.attachments);
    }
    Ok(claimed.claimed_paths)
}

/// After an accepted command: the copies its stored message (or answer) does not use go.
pub async fn settle_accepted(state: &crate::SharedState, command: &Value, claimed: Vec<PathBuf>) {
    if claimed.is_empty() {
        return;
    }
    let dir = state.config.attachments_dir();
    let thread_id = field(command, "threadId").to_owned();
    let accepted: Vec<Value> = match field(command, "type") {
        "runtime-request.respond" => {
            let items = read_payloads(
                state,
                "SELECT payload_json FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1 AND type = 'user_input_request'
                   AND json_extract(payload_json, '$.requestId') = ?2",
                vec![thread_id, field(command, "requestId").to_owned()],
            )
            .await;
            // Without the resolved question the delivery is ambiguous: the copies stay.
            if items.is_empty() {
                return;
            }
            items
                .iter()
                .filter_map(|item| item["questionAnswer"]["attachmentsByQuestionId"].as_object())
                .flat_map(|by_question| by_question.values())
                .filter_map(Value::as_array)
                .flatten()
                .cloned()
                .collect()
        }
        "queued-run.edit" => read_payloads(
            state,
            "SELECT m.payload_json FROM orchestration_v2_projection_runs r
             JOIN orchestration_v2_projection_messages m
               ON m.message_id = json_extract(r.payload_json, '$.userMessageId')
             WHERE r.run_id = ?1",
            vec![field(command, "runId").to_owned()],
        )
        .await
        .iter()
        .flat_map(crate::provider::attachments::of_message)
        .collect(),
        _ => read_payloads(
            state,
            "SELECT payload_json FROM orchestration_v2_projection_messages WHERE message_id = ?1",
            vec![field(command, "messageId").to_owned()],
        )
        .await
        .iter()
        .flat_map(crate::provider::attachments::of_message)
        .collect(),
    };
    release_unused(&dir, &claimed, &accepted);
}

/// `ThreadMessageIntake.launchThread` before the launch: the first message's pending uploads.
pub fn prepare_launch(
    dir: &Path,
    thread_id: Option<&str>,
    attachments: &mut Vec<Value>,
    context: Option<&mut Value>,
) -> Result<Vec<PathBuf>, ClaimError> {
    validate_limits(attachments)?;
    if !attachments.iter().any(is_pending) {
        return Ok(Vec::new());
    }
    let Some(thread_id) = thread_id else {
        return Err(ClaimError(
            "Uploaded attachments need a thread id at launch.".into(),
        ));
    };
    let claimed = claim_pending(dir, thread_id, attachments)?;
    if let Some(context) = context.filter(|context| context.is_object()) {
        remap_context(context, attachments, &claimed.attachments);
    }
    *attachments = claimed.attachments;
    Ok(claimed.claimed_paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_upload_is_copied_under_the_thread_id() {
        let dir = std::env::temp_dir().join(format!("t3-claims-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pending = "pending-0123abcd-0000-4000-8000-000000000000-txt";
        std::fs::write(dir.join(format!("{pending}.txt")), b"hello").unwrap();
        let attachment = json!({"type": "file", "id": pending, "name": "Notes.txt", "mimeType": "Text/Plain", "sizeBytes": 5});
        let claimed = claim_pending(&dir, "Thread 1", std::slice::from_ref(&attachment)).unwrap();
        let id = claimed.attachments[0]["id"].as_str().unwrap();
        assert!(id.starts_with("thread-1-") && id.ends_with("-txt"));
        assert_eq!(claimed.attachments[0]["mimeType"], "text/plain");
        assert!(dir.join(format!("{id}.txt")).exists());
        assert_eq!(claimed.claimed_paths.len(), 1);
        release_unused(&dir, &claimed.claimed_paths, &[]);
        assert!(!dir.join(format!("{id}.txt")).exists());

        let mut wrong = attachment;
        wrong["sizeBytes"] = json!(4);
        let error = claim_pending(&dir, "thread-1", &[wrong]).err().unwrap();
        assert_eq!(
            error.0,
            "Attachment 'Notes.txt' cannot be sent: stored size does not match."
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
