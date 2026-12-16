//! Attachment ids and paths (`apps/server/src/attachmentStore.ts`, `attachmentPaths.ts`). Every
//! path is confined to the attachments folder before it is touched.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::workspace::paths;

static ATTACHMENT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        "(?i)^([a-z0-9_]+(?:-[a-z0-9_]+)*)-([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:-([a-z0-9]{1,10}))?$",
    )
    .expect("attachment id pattern")
});

pub const PENDING_SEGMENT: &str = "pending";
const THREAD_SEGMENT_MAX_CHARS: usize = 80;
const PENDING_MAX_AGE_MS: u128 = 24 * 60 * 60 * 1000;
const PARTIAL_UPLOAD_MAX_AGE_MS: u128 = 60 * 60 * 1000;

const FILENAME_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".tiff",
    ".webp", ".bin",
];

/// `normalizeAttachmentRelativePath`.
pub fn normalize_relative(raw: &str) -> Option<String> {
    let normalized = paths::normalize(raw);
    let normalized = normalized.trim_start_matches(['/', '\\']);
    if normalized.is_empty() || normalized.starts_with("..") || normalized.contains('\0') {
        return None;
    }
    Some(normalized.replace('\\', "/"))
}

/// `resolveAttachmentRelativePath`: the path only when it stays strictly inside the folder.
pub fn resolve_relative(dir: &Path, relative: &str) -> Option<PathBuf> {
    let relative = normalize_relative(relative)?;
    let root = paths::resolve(&[&dir.to_string_lossy()]);
    let file = paths::resolve(&[&paths::join(&[&root, &relative])]);
    file.starts_with(&format!("{}/", root.trim_end_matches('/')))
        .then(|| PathBuf::from(file))
}

fn normalized_id(id: &str) -> Option<String> {
    let normalized = normalize_relative(id)?;
    (!normalized.contains('/') && !normalized.contains('.')).then_some(normalized)
}

/// `parseAttachmentFileExtension`.
pub fn file_extension(id: &str) -> Option<String> {
    let normalized = normalized_id(id)?;
    ATTACHMENT_ID
        .captures(&normalized)?
        .get(3)
        .map(|m| m.as_str().to_lowercase())
}

/// `parseThreadSegmentFromAttachmentId`.
pub fn thread_segment(id: &str) -> Option<String> {
    let normalized = normalized_id(id)?;
    ATTACHMENT_ID
        .captures(&normalized)?
        .get(1)
        .map(|m| m.as_str().to_lowercase())
}

/// `resolveAttachmentPathById`: the stored file for an id, when it exists.
pub fn resolve_by_id(dir: &Path, id: &str) -> Option<PathBuf> {
    let normalized = normalized_id(id)?;
    if let Some(extension) = file_extension(&normalized) {
        return resolve_relative(dir, &format!("{normalized}.{extension}")).filter(|p| p.exists());
    }
    FILENAME_EXTENSIONS
        .iter()
        .filter_map(|extension| resolve_relative(dir, &format!("{normalized}{extension}")))
        .find(|path| path.exists())
}

/// `attachmentFileExtension`: a stored file's extension, `.bin` when unsafe.
pub fn attachment_file_extension(name: &str) -> String {
    let extension = paths::extname(name).to_lowercase();
    let valid = extension.len() >= 2
        && extension.len() <= 11
        && extension[1..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    // .part is reserved for pending uploads; the stale-upload sweep would delete stored files.
    if extension == ".part" || !valid {
        ".bin".into()
    } else {
        extension
    }
}

fn id_extension_suffix(extension: Option<&str>) -> String {
    let Some(extension) = extension.filter(|e| !e.is_empty()) else {
        return String::new();
    };
    let normalized = extension.trim_start_matches('.').to_lowercase();
    let valid = (1..=10).contains(&normalized.len())
        && normalized
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if valid {
        format!("-{normalized}")
    } else {
        "-bin".into()
    }
}

/// `createPendingAttachmentId`.
pub fn create_pending_id(extension: Option<&str>) -> String {
    format!(
        "{PENDING_SEGMENT}-{}{}",
        uuid::Uuid::new_v4(),
        id_extension_suffix(extension)
    )
}

/// `createAttachmentId`: a thread's own id for a file it claims.
pub fn create_id(thread_id: &str, extension: Option<&str>) -> Option<String> {
    Some(format!(
        "{}-{}{}",
        safe_thread_segment(thread_id)?,
        uuid::Uuid::new_v4(),
        id_extension_suffix(extension)
    ))
}

/// `parseAttachmentUuid`.
pub fn attachment_uuid(id: &str) -> Option<String> {
    let normalized = normalized_id(id)?;
    ATTACHMENT_ID
        .captures(&normalized)?
        .get(2)
        .map(|m| m.as_str().to_lowercase())
}

/// `toSafeThreadAttachmentSegment`.
pub fn safe_thread_segment(thread_id: &str) -> Option<String> {
    let lower = thread_id.trim().to_lowercase();
    let mut segment = String::new();
    let mut in_run = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-' {
            segment.push(ch);
            in_run = false;
        } else if !in_run {
            segment.push('-');
            in_run = true;
        }
    }
    let mut collapsed = String::new();
    for ch in segment.chars() {
        if ch == '-' && collapsed.ends_with('-') {
            continue;
        }
        collapsed.push(ch);
    }
    let trimmed = collapsed.trim_matches(['-', '_']);
    let truncated: String = trimmed.chars().take(THREAD_SEGMENT_MAX_CHARS).collect();
    let segment = truncated.trim_end_matches(['-', '_']);
    if segment.is_empty() {
        return None;
    }
    Some(if segment == PENDING_SEGMENT {
        "_pending".into()
    } else {
        segment.to_owned()
    })
}

/// `createDeterministicAttachmentId`.
pub fn deterministic_id(thread_id: &str, stable_key: &str) -> Option<String> {
    let segment = safe_thread_segment(thread_id)?;
    let key = serde_json::to_string(&[thread_id, stable_key]).expect("json");
    let hash = hex(&Sha256::digest(key.as_bytes()));
    let hash = &hash[..32];
    Some(format!(
        "{segment}-{}-{}-{}-{}-{}",
        &hash[..8],
        &hash[8..12],
        &hash[12..16],
        &hash[16..20],
        &hash[20..]
    ))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_id_from_relative_path(relative: &str) -> Option<String> {
    let normalized = normalize_relative(relative)?;
    if normalized.contains('/') {
        return None;
    }
    let index = normalized.rfind('.').filter(|i| *i > 0)?;
    let id = &normalized[..index];
    (!id.is_empty() && !id.contains('.')).then(|| id.to_owned())
}

/// `sweepStalePendingAttachments`: expired pending uploads and abandoned `.part` files.
pub fn sweep_stale_pending(dir: &Path, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut deleted = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let partial = name.ends_with(".part");
        if !partial {
            let base = match name.strip_suffix(".txt") {
                Some(stem) if stem.contains('.') => stem,
                _ => name.as_str(),
            };
            let pending = parse_id_from_relative_path(base)
                .and_then(|id| thread_segment(&id))
                .is_some_and(|segment| segment == PENDING_SEGMENT);
            if !pending {
                continue;
            }
        }
        let Some(path) = resolve_relative(dir, &name) else {
            continue;
        };
        let max_age = if partial {
            PARTIAL_UPLOAD_MAX_AGE_MS
        } else {
            PENDING_MAX_AGE_MS
        };
        let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified()) else {
            continue;
        };
        let age = now
            .duration_since(modified)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        if age > max_age && std::fs::remove_file(&path).is_ok() {
            deleted += 1;
        }
    }
    deleted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confines_attachment_paths_to_the_folder() {
        let dir = Path::new("/srv/attachments");
        assert_eq!(
            resolve_relative(dir, "a.png"),
            Some(PathBuf::from("/srv/attachments/a.png"))
        );
        assert_eq!(resolve_relative(dir, "../secrets/x.bin"), None);
        assert_eq!(resolve_relative(dir, "a/../../x"), None);
        assert_eq!(
            resolve_relative(dir, "/etc/passwd"),
            Some(PathBuf::from("/srv/attachments/etc/passwd"))
        );
        assert_eq!(resolve_relative(dir, "."), None);
        assert_eq!(resolve_relative(dir, "a\0b"), None);
        assert_eq!(resolve_by_id(dir, "../x"), None);
        assert_eq!(resolve_by_id(dir, "a.b"), None);
    }

    #[test]
    fn parses_and_creates_ids_like_node() {
        let id = "pending-0f8b7c1e-1234-4abc-8def-0123456789ab-pdf";
        assert_eq!(file_extension(id).as_deref(), Some("pdf"));
        assert_eq!(thread_segment(id).as_deref(), Some("pending"));
        assert_eq!(attachment_file_extension("Doc.PDF"), ".pdf");
        assert_eq!(attachment_file_extension("x.part"), ".bin");
        assert_eq!(attachment_file_extension("noext"), ".bin");
        assert!(create_pending_id(Some(".svg")).ends_with("-svg"));
        assert_eq!(
            safe_thread_segment(" Thread #1 ").as_deref(),
            Some("thread-1")
        );
        assert_eq!(safe_thread_segment("pending").as_deref(), Some("_pending"));
        assert_eq!(safe_thread_segment("--"), None);
        let id = deterministic_id("thread-1", "msg:0:abc").unwrap();
        assert!(ATTACHMENT_ID.is_match(&id));
    }
}
