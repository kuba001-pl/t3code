//! Path confinement and safe opens for served files (`AssetAccess.ts` canonical resolution,
//! `MediaFile.ts`, `WorkspacePreviewRevisions.ts`). A served path is always the canonical
//! (symlink-free) path, re-checked against its root, never a server-internal file.

use std::fs::{File, Metadata};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::{LazyLock, Mutex};

use crate::SharedState;
use crate::workspace::files::is_server_internal_path;
use crate::workspace::paths;

const PREVIEW_ASSET_EXTENSIONS: &[&str] = &[
    ".htm", ".html", ".pdf", ".avif", ".gif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".webp",
    ".m4v", ".mp4", ".ogv", ".webm", ".aac", ".flac", ".m4a", ".mp3", ".oga", ".ogg", ".opus",
    ".wav", ".css", ".js", ".mjs", ".otf", ".ttf", ".woff", ".woff2",
];

/// `isPreviewDependencyPath`: what an HTML preview may load next to itself. No hidden segment.
pub fn is_preview_dependency_path(file_path: &str) -> bool {
    !file_path.is_empty()
        && !file_path.contains('\0')
        && !file_path.split(['/', '\\']).any(|s| s.starts_with('.'))
        && PREVIEW_ASSET_EXTENSIONS.contains(&paths::extname(file_path).to_lowercase().as_str())
}

/// Missing paths (ENOENT) read as absent; other failures surface.
fn optional<T>(result: std::io::Result<T>) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// `fs.realPath`.
pub fn canonical_path(path: &str) -> std::io::Result<String> {
    std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned())
}

/// `resolveCanonicalFile`: the canonical regular file at `path`, unless it is server-internal.
pub fn resolve_canonical_file(state: &SharedState, path: &str) -> std::io::Result<Option<String>> {
    let Some(canonical) = optional(canonical_path(path))? else {
        return Ok(None);
    };
    let Some(info) = optional(std::fs::metadata(&canonical))? else {
        return Ok(None);
    };
    if !info.is_file() || is_server_internal_path(state, &canonical) {
        return Ok(None);
    }
    Ok(Some(canonical))
}

/// `resolveCanonicalWorkspaceFile`: the canonical file for `relative_path`, only while it stays
/// inside the canonical root (a symlink out of the root is refused). With `preview_base`, the
/// file must also be a preview dependency below that folder; only the opened entry itself may
/// resolve elsewhere in the root.
pub fn resolve_canonical_workspace_file(
    state: &SharedState,
    workspace_root: &str,
    relative_path: &str,
    preview_base: Option<&str>,
    preview_entry: bool,
) -> std::io::Result<Option<String>> {
    canonical_workspace_file(
        &|file| is_server_internal_path(state, file),
        workspace_root,
        relative_path,
        preview_base,
        preview_entry,
    )
}

fn canonical_workspace_file(
    is_internal: &dyn Fn(&str) -> bool,
    workspace_root: &str,
    relative_path: &str,
    preview_base: Option<&str>,
    preview_entry: bool,
) -> std::io::Result<Option<String>> {
    let Ok((absolute, _)) = paths::resolve_within_root(workspace_root, relative_path) else {
        return Ok(None);
    };
    let (Some(root), Some(file)) = (
        optional(canonical_path(workspace_root))?,
        optional(canonical_path(&absolute))?,
    ) else {
        return Ok(None);
    };
    let relative = paths::relative(&root, &file);
    if relative.is_empty() || relative.starts_with("..") || paths::is_absolute(&relative) {
        return Ok(None);
    }
    if let Some(base) = preview_base {
        let below_base = match optional(canonical_path(&paths::join(&[&root, base])))? {
            Some(canonical_base) => paths::relative(&canonical_base, &file),
            None => "..".into(),
        };
        let outside_base = below_base.starts_with("..") || paths::is_absolute(&below_base);
        if outside_base && !preview_entry {
            return Ok(None);
        }
        if !is_preview_dependency_path(if outside_base { &relative } else { &below_base }) {
            return Ok(None);
        }
    }
    let Some(info) = optional(std::fs::metadata(&file))? else {
        return Ok(None);
    };
    if !info.is_file() || is_internal(&file) {
        return Ok(None);
    }
    Ok(Some(file))
}

/// An opened media file whose descriptor was checked against the path it was opened by.
pub struct OpenMedia {
    pub file: File,
    pub info: Metadata,
}

/// `openMediaFile`: no-follow, non-blocking open (a swapped-in FIFO cannot hang the request),
/// accepted only when the path is canonical and still names the opened file, and, with
/// `identity`, the same device and inode the URL was minted for.
pub fn open_media_file(
    path: &str,
    identity: Option<(&str, &str)>,
) -> std::io::Result<Option<OpenMedia>> {
    let matches = |info: &Metadata| {
        identity.is_none_or(|(device, inode)| {
            info.dev().to_string() == device && info.ino().to_string() == inode
        })
    };
    let before = std::fs::symlink_metadata(path)?;
    if !before.is_file() || before.ino() == 0 || !matches(&before) {
        return Ok(None);
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            rustix::fs::OFlags::NOFOLLOW.bits() as i32 | rustix::fs::OFlags::NONBLOCK.bits() as i32,
        )
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file()
        || info.dev() != before.dev()
        || info.ino() != before.ino()
        || !matches(&info)
    {
        return Ok(None);
    }
    if canonical_path(path)? != path {
        return Ok(None);
    }
    let after = std::fs::symlink_metadata(path)?;
    if !after.is_file() || info.dev() != after.dev() || info.ino() != after.ino() {
        return Ok(None);
    }
    Ok(Some(OpenMedia { file, info }))
}

fn nanos(seconds: i64, nanos: i64) -> i128 {
    i128::from(seconds) * 1_000_000_000 + i128::from(nanos)
}

/// `mediaFileRevision`: identity, size and nanosecond times.
pub fn media_file_revision(info: &Metadata) -> String {
    format!(
        "{}:{}:{}:{}:{}",
        info.dev(),
        info.ino(),
        info.size(),
        nanos(info.mtime(), info.mtime_nsec()),
        nanos(info.ctime(), info.ctime_nsec())
    )
}

/// `readFileRevision`: follows links, as serving the path does.
fn read_file_revision(path: &str) -> Option<String> {
    std::fs::metadata(path)
        .ok()
        .map(|m| media_file_revision(&m))
}

/// Up to `limit` bytes from the start of an opened file.
pub fn read_header(file: &File, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::with_capacity(limit.min(64 * 1024));
    file.take(limit as u64).read_to_end(&mut buffer)?;
    Ok(buffer)
}

/// `readImageDimensionsFromHeader`.
pub fn image_dimensions_at(path: &str) -> Option<(u32, u32)> {
    let opened = open_media_file(path, None).ok().flatten()?;
    let header = read_header(&opened.file, super::mime::IMAGE_DIMENSIONS_HEADER_BYTES).ok()?;
    super::mime::read_image_dimensions(&header)
}

const MAX_TRACKED_DOCUMENTS: usize = 64;
const MAX_TRACKED_FILES_PER_DOCUMENT: usize = 256;

struct DocumentState {
    version: u64,
    overflowed: bool,
    files: Vec<(String, Option<String>)>,
}

struct Revisions {
    versions: u64,
    /// Least recently minted first.
    documents: Vec<((String, String), DocumentState)>,
}

static PROCESS_ID: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());
static REVISIONS: Mutex<Revisions> = Mutex::new(Revisions {
    versions: 0,
    documents: Vec::new(),
});

fn record(versions: &mut u64, state: &mut DocumentState, relative: &str, revision: Option<String>) {
    let full = state.files.len() >= MAX_TRACKED_FILES_PER_DOCUMENT;
    match state.files.iter_mut().find(|(path, _)| path == relative) {
        None if full => state.overflowed = true,
        None => state.files.push((relative.to_owned(), revision)),
        Some((_, current)) if *current == revision => {}
        Some((_, current)) => {
            *current = revision;
            *versions += 1;
            state.version = *versions;
        }
    }
}

/// `WorkspacePreviewRevisions.revision`: changes only when the page or a file it loaded changes.
pub fn preview_revision(workspace_root: &str, entry_relative_path: &str) -> Option<String> {
    let mut revisions = REVISIONS.lock().expect("preview revisions");
    let Revisions {
        versions,
        documents,
    } = &mut *revisions;
    let key = (workspace_root.to_owned(), entry_relative_path.to_owned());
    let state = match documents.iter().position(|(k, _)| *k == key) {
        Some(index) => documents.remove(index).1,
        None => {
            *versions += 1;
            DocumentState {
                version: *versions,
                overflowed: false,
                files: Vec::new(),
            }
        }
    };
    documents.push((key, state));
    if documents.len() > MAX_TRACKED_DOCUMENTS {
        documents.remove(0);
    }
    let state = &mut documents.last_mut().expect("just pushed").1;
    let mut relatives = vec![entry_relative_path.to_owned()];
    for (path, _) in &state.files {
        if !relatives.contains(path) {
            relatives.push(path.clone());
        }
    }
    for relative in relatives {
        let revision = read_file_revision(&paths::join(&[workspace_root, &relative]));
        record(versions, state, &relative, revision);
    }
    (!state.overflowed).then(|| format!("{}:{}", *PROCESS_ID, state.version))
}

/// `WorkspacePreviewRevisions.observe`: a file the page requested, found or not.
pub fn observe_preview_file(workspace_root: &str, entry_relative_path: &str, relative: &str) {
    let mut revisions = REVISIONS.lock().expect("preview revisions");
    let Revisions {
        versions,
        documents,
    } = &mut *revisions;
    let key = (workspace_root.to_owned(), entry_relative_path.to_owned());
    if let Some((_, state)) = documents.iter_mut().find(|(k, _)| *k == key) {
        let revision = read_file_revision(&paths::join(&[workspace_root, relative]));
        record(versions, state, relative, revision);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_dependencies_never_include_hidden_segments() {
        assert!(is_preview_dependency_path("sub/a.css"));
        assert!(is_preview_dependency_path("img.PNG"));
        assert!(!is_preview_dependency_path(".env/a.css"));
        assert!(!is_preview_dependency_path("sub/../a.css"));
        assert!(!is_preview_dependency_path("a\\..\\b.css"));
        assert!(!is_preview_dependency_path("notes.txt"));
        assert!(!is_preview_dependency_path(""));
    }

    #[test]
    fn workspace_files_never_resolve_through_a_link_out_of_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("ws");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(base.join("secret.png"), "s").unwrap();
        std::fs::write(root.join("img.png"), "i").unwrap();
        std::fs::write(root.join("sub/a.css"), "c").unwrap();
        std::fs::write(root.join(".git/x.css"), "g").unwrap();
        std::os::unix::fs::symlink(base.join("secret.png"), root.join("link.png")).unwrap();
        std::os::unix::fs::symlink(&base, root.join("up")).unwrap();
        let root = root.to_string_lossy().into_owned();
        let resolve = |relative: &str, preview: Option<&str>, entry: bool| {
            canonical_workspace_file(&|_| false, &root, relative, preview, entry).unwrap()
        };
        assert_eq!(
            resolve("img.png", None, false),
            Some(format!("{root}/img.png"))
        );
        assert_eq!(resolve("link.png", None, false), None);
        assert_eq!(resolve("up/secret.png", None, false), None);
        assert_eq!(resolve("../secret.png", None, false), None);
        assert_eq!(resolve("sub", None, false), None);
        assert_eq!(
            resolve("sub/a.css", Some("sub"), false),
            Some(format!("{root}/sub/a.css"))
        );
        assert_eq!(resolve("img.png", Some("sub"), false), None);
        assert_eq!(resolve(".git/x.css", Some("."), false), None);
        assert_eq!(
            canonical_workspace_file(&|_| true, &root, "img.png", None, false).unwrap(),
            None
        );
    }

    #[test]
    fn revisions_move_only_when_a_tracked_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        std::fs::write(dir.path().join("page.html"), "a").unwrap();
        let first = preview_revision(&root, "page.html").unwrap();
        assert_eq!(preview_revision(&root, "page.html").unwrap(), first);
        observe_preview_file(&root, "page.html", "a.css");
        std::fs::write(dir.path().join("a.css"), "x").unwrap();
        assert_ne!(preview_revision(&root, "page.html").unwrap(), first);
    }
}
