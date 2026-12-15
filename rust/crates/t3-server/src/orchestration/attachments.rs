//! The `attachment.cleanup` effect (`ResourceCleanupService.cleanupAttachments`): removes stored
//! attachment files and their `.txt` extracts, by attachment id, inside the attachments folder.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::Connection;

/// `ATTACHMENT_ID_PATTERN`: `<thread segment>-<uuid>[-<extension>]`.
static ATTACHMENT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        "(?i)^([a-z0-9_]+(?:-[a-z0-9_]+)*)-([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:-([a-z0-9]{1,10}))?$",
    )
    .expect("attachment id pattern")
});

/// `ATTACHMENT_FILENAME_EXTENSIONS`: the safe image extensions, then `.bin`.
const FILENAME_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".tiff",
    ".webp", ".bin",
];

/// `NodePath.normalize` for the relative paths attachments use.
fn normalize(raw: &str) -> String {
    let absolute = raw.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

/// `normalizeAttachmentRelativePath`.
fn normalize_relative(raw: &str) -> Option<String> {
    let normalized = normalize(raw);
    let normalized = normalized.trim_start_matches(['/', '\\']);
    if normalized.is_empty() || normalized.starts_with("..") || normalized.contains('\0') {
        return None;
    }
    Some(normalized.replace('\\', "/"))
}

/// `resolveAttachmentRelativePath`: the path, only when it stays inside the folder.
fn resolve_relative(dir: &Path, relative: &str) -> Option<PathBuf> {
    let relative = normalize_relative(relative)?;
    let path = dir.join(&relative);
    path.starts_with(dir).then_some(path)
}

/// `parseAttachmentFileExtension`.
fn file_extension(id: &str) -> Option<String> {
    let normalized = normalize_relative(id)?;
    if normalized.contains('/') || normalized.contains('.') {
        return None;
    }
    ATTACHMENT_ID
        .captures(&normalized)?
        .get(3)
        .map(|extension| extension.as_str().to_lowercase())
}

/// `attachmentIsPendingUpload`: an upload not yet claimed by a thread.
pub fn is_pending_upload(id: &str) -> bool {
    normalize_relative(id)
        .filter(|normalized| !normalized.contains('/') && !normalized.contains('.'))
        .and_then(|normalized| {
            ATTACHMENT_ID
                .captures(&normalized)?
                .get(1)
                .map(|segment| segment.as_str().eq_ignore_ascii_case("pending"))
        })
        .unwrap_or(false)
}

/// `resolveAttachmentPathById`: the stored file for an id, when it exists.
fn resolve_by_id(dir: &Path, id: &str) -> Option<PathBuf> {
    let normalized = normalize_relative(id)?;
    if normalized.contains('/') || normalized.contains('.') {
        return None;
    }
    if let Some(extension) = file_extension(&normalized) {
        return resolve_relative(dir, &format!("{normalized}.{extension}")).filter(|p| p.exists());
    }
    FILENAME_EXTENSIONS
        .iter()
        .filter_map(|extension| resolve_relative(dir, &format!("{normalized}{extension}")))
        .find(|path| path.exists())
}

/// Removes each attachment's file and extract; a missing file is already clean.
pub fn cleanup(dir: &Path, ids: &[String]) -> std::io::Result<()> {
    for id in ids {
        let path = resolve_by_id(dir, id).or_else(|| {
            file_extension(id)
                .and_then(|extension| resolve_relative(dir, &format!("{id}.{extension}")))
        });
        let Some(path) = path else {
            continue;
        };
        let mut extract = path.clone().into_os_string();
        extract.push(".txt");
        for target in [path, PathBuf::from(extract)] {
            match std::fs::remove_file(&target) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
    }
    Ok(())
}

/// `getThreadAttachmentIds(thread, { includeShownByLiveFork: true })`: files the thread still
/// shows (messages, question answers, a guest's pending uploads). Rendered HTML outputs are not
/// counted: this server records none, and cleanup ids never name them.
pub fn referenced(connection: &Connection, thread_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT DISTINCT json_extract(attachment.value, '$.id')
         FROM orchestration_v2_projection_messages AS message,
           json_each(message.payload_json, '$.attachments') AS attachment
         WHERE message.thread_id = ?1
         UNION
         SELECT DISTINCT json_extract(attachment.value, '$.id')
         FROM orchestration_v2_projection_turn_items AS item,
           json_each(item.payload_json, '$.questionAnswer.attachmentsByQuestionId') AS question,
           json_each(question.value) AS attachment
         WHERE item.thread_id = ?1 AND item.type = 'user_input_request'
         UNION
         SELECT DISTINCT json_extract(attachment.value, '$.id')
         FROM orchestration_v2_projection_threads AS thread,
           json_each(thread.payload_json, '$.guestShare.messages') AS message,
           json_each(message.value, '$.attachments') AS attachment
         WHERE thread.thread_id = ?1 AND json_extract(message.value, '$.status') = 'pending'",
    )?;
    let ids = statement
        .query_map([thread_id], |row| row.get::<_, Option<String>>(0))?
        .filter_map(|row| row.ok().flatten())
        .collect();
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_resolve_inside_the_folder_only() {
        let dir = std::env::temp_dir().join(format!("t3-attachments-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let id = "thread_1-0123abcd-0000-4000-8000-000000000000-png";
        std::fs::write(dir.join(format!("{id}.png")), b"x").unwrap();
        std::fs::write(dir.join(format!("{id}.png.txt")), b"x").unwrap();
        assert_eq!(file_extension(id).as_deref(), Some("png"));
        assert!(resolve_by_id(&dir, "../escape").is_none());
        assert!(file_extension("a.b").is_none());
        cleanup(&dir, &[id.to_owned(), "missing-id".to_owned()]).unwrap();
        assert!(!dir.join(format!("{id}.png")).exists());
        assert!(!dir.join(format!("{id}.png.txt")).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
