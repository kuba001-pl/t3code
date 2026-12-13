//! `WorkspaceFileSystem` (`apps/server/src/workspace/WorkspaceFileSystem.ts`): metadata for
//! chips, contained project file reads and writes.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;

use super::paths::{self, OutsideRoot};
use super::wire::{io_defect, tagged_defect};
use crate::SharedState;

const PROJECT_READ_FILE_MAX_BYTES: u64 = 1024 * 1024;
const FILE_READ_LANES: usize = 2;
const FILE_READ_TIMEOUT: Duration = Duration::from_secs(10);
const UTF8_BOM: &str = "\u{FEFF}";

fn read_lanes() -> &'static Semaphore {
    static LANES: OnceLock<Semaphore> = OnceLock::new();
    LANES.get_or_init(|| Semaphore::new(FILE_READ_LANES))
}

/// Runs a blocking read in one of the two read lanes, giving up waiting after ten seconds (the
/// read keeps its lane until the OS call returns).
async fn in_read_lane<T: Send + 'static>(read: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let work = async {
        let permit = read_lanes().acquire().await.expect("never closed");
        let handle = tokio::task::spawn_blocking(move || {
            let result = read();
            drop(permit);
            result
        });
        handle.await.ok()
    };
    tokio::time::timeout(FILE_READ_TIMEOUT, work)
        .await
        .ok()
        .flatten()
}

fn is_git_metadata_name(segment: &str) -> bool {
    let name = segment.split(':').next().unwrap_or_default();
    let name = name.trim_end_matches(['.', ' ']).to_uppercase();
    name == ".GIT" || name == "GIT~1"
}

fn image_mime_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("image/webp");
    }
    None
}

/// `fileHeaderMimeType`.
pub fn file_header_mime_type(bytes: &[u8]) -> Option<&'static str> {
    if let Some(mime) = image_mime_type(bytes) {
        return Some(mime);
    }
    if bytes.starts_with(&[0x50, 0x4b, 0x03, 0x04]) || bytes.starts_with(&[0x50, 0x4b, 0x05, 0x06])
    {
        return Some("application/zip");
    }
    let header = String::from_utf8_lossy(bytes);
    if header.starts_with("%PDF-") {
        return Some("application/pdf");
    }
    if header.starts_with("SQLite format 3\0") {
        return Some("application/vnd.sqlite3");
    }
    static SHEBANG: OnceLock<regex::Regex> = OnceLock::new();
    let shebang =
        SHEBANG.get_or_init(|| regex::Regex::new(r"^#![ \t]*([^ \t\n]+)([^\n]*)").expect("valid"));
    let captures = shebang.captures(&header)?;
    let command = captures.get(1).map_or("", |m| m.as_str());
    let args = captures.get(2).map_or("", |m| m.as_str());
    let executable = command.rsplit('/').next().unwrap_or(command);
    let mut interpreter = executable.to_owned();
    if executable == "env" {
        static WORD: OnceLock<regex::Regex> = OnceLock::new();
        let word = WORD
            .get_or_init(|| regex::Regex::new(r#"(?:[^\s"']+|"[^"]*"|'[^']*')+"#).expect("valid"));
        let mut words: Vec<String> = word
            .find_iter(args)
            .map(|m| m.as_str().replace(['"', '\''], ""))
            .collect();
        static SPLIT: OnceLock<regex::Regex> = OnceLock::new();
        static VALUED: OnceLock<regex::Regex> = OnceLock::new();
        let split = SPLIT
            .get_or_init(|| regex::Regex::new(r"^(?:-S|--split-string=)(.+)$").expect("valid"));
        let valued = VALUED.get_or_init(|| {
            regex::Regex::new(r"^(?:-[iv0]*[uaCP]|--argv0|--unset|--chdir)$").expect("valid")
        });
        let mut index = 0;
        while index < words.len() {
            let word = words[index].clone();
            if let Some(rest) = split.captures(&word).and_then(|c| c.get(1)) {
                words[index] = rest.as_str().to_owned();
            } else if word.starts_with('-') || word.contains('=') {
                index += if valued.is_match(&word) { 2 } else { 1 };
            } else {
                break;
            }
        }
        interpreter = words.get(index).cloned().unwrap_or_default();
    }
    let has = |pattern: &str| {
        regex::Regex::new(pattern)
            .expect("valid")
            .is_match(&interpreter)
    };
    if has(r"\bpython[\d.]*\b") {
        return Some("text/x-python");
    }
    if has(r"\b(?:node|nodejs)\b") {
        return Some("text/javascript");
    }
    if has(r"\bruby\b") {
        return Some("text/x-ruby");
    }
    if has(r"\b(?:sh|bash|zsh|fish)\b") {
        return Some("text/x-shellscript");
    }
    None
}

fn realpath(path: &str) -> std::io::Result<String> {
    std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned())
}

/// `makeIsServerInternalPath`.
pub fn is_server_internal_path(state: &SharedState, file: &str) -> bool {
    let real = |value: &str| realpath(value).unwrap_or_else(|_| paths::resolve(&[value]));
    let file = real(file);
    let state_dir = real(&state.config.state_dir.to_string_lossy());
    let secrets_dir = real(&state.config.secrets_dir().to_string_lossy());
    paths::is_within_root(&file, &secrets_dir)
        || (paths::dirname(&file) == state_dir && paths::basename(&file).contains(".sqlite"))
        || paths::is_within_root(&file, "/dev/fd")
}

async fn metadata_for_path(state: &SharedState, requested: &str) -> Value {
    let expanded = paths::expand_home(requested);
    if !paths::is_absolute(&expanded) || paths::is_network_path(&expanded) {
        return Value::Null;
    }
    let Ok(stat) = std::fs::metadata(&expanded) else {
        return Value::Null;
    };
    if is_server_internal_path(state, &expanded) {
        return Value::Null;
    }
    if stat.is_dir() {
        return json!({"kind": "directory"});
    }
    if !stat.is_file() {
        return json!({"kind": "other"});
    }
    let mut mime = None;
    if paths::extname(&expanded).is_empty() && stat.len() > 0 {
        let path = expanded.clone();
        mime = in_read_lane(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc_o_nonblock())
                .open(&path)
                .ok()?;
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            let mut buffer = [0u8; 512];
            let mut read = 0;
            let mut file = file;
            while read < buffer.len() {
                match file.read(&mut buffer[read..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => read += n,
                }
            }
            file_header_mime_type(&buffer[..read])
        })
        .await
        .flatten();
    }
    let mut entry = json!({"kind": "file", "byteLength": stat.len()});
    if let Some(mime) = mime {
        entry["mimeType"] = json!(mime);
    }
    entry
}

const fn libc_o_nonblock() -> i32 {
    0o4000
}

const fn libc_o_nofollow() -> i32 {
    0o400000
}

/// `filesystem.getMetadata`.
pub async fn get_metadata(state: &SharedState, requested: &[String]) -> Value {
    let mut unique: Vec<&String> = Vec::new();
    for path in requested {
        if !unique.contains(&path) {
            unique.push(path);
        }
    }
    let entries =
        futures_util::future::join_all(unique.iter().map(|path| metadata_for_path(state, path)))
            .await;
    let by_path: std::collections::HashMap<&String, Value> =
        unique.into_iter().zip(entries).collect();
    json!({"entries": requested.iter().map(|p| by_path.get(p).cloned().unwrap_or(Value::Null)).collect::<Vec<_>>()})
}

/// A `WorkspaceFileSystem` failure, mapped to the `Project*FileError` fields.
#[derive(Debug)]
pub enum FileError {
    Outside(OutsideRoot),
    Unknown {
        cwd: String,
        cause: Option<Value>,
    },
    Operation {
        workspace_root: String,
        relative_path: String,
        resolved_path: String,
        operation_path: String,
        operation: &'static str,
        cause: Value,
    },
    Escape {
        workspace_root: String,
        relative_path: String,
        resolved_root: String,
        resolved_path: String,
    },
    NotFile {
        workspace_root: String,
        relative_path: String,
        resolved_path: String,
    },
    Binary {
        workspace_root: String,
        relative_path: String,
        resolved_path: String,
    },
}

impl FileError {
    fn defect(&self) -> Value {
        match self {
            Self::Outside(outside) => outside.defect(),
            Self::Unknown { cwd, cause } => tagged_defect(
                "UnknownWorkspaceError",
                super::known::unknown_message(cwd),
                cause.clone(),
            ),
            Self::Operation {
                workspace_root,
                relative_path,
                resolved_path,
                operation_path,
                operation,
                cause,
            } => tagged_defect(
                "WorkspaceFileSystemOperationError",
                format!(
                    "Workspace file operation '{operation}' failed at '{operation_path}' for resolved path '{resolved_path}' (requested as '{relative_path}' in '{workspace_root}')."
                ),
                Some(cause.clone()),
            ),
            Self::Escape {
                workspace_root,
                relative_path,
                resolved_path,
                ..
            } => tagged_defect(
                "WorkspaceFilePathEscapeError",
                format!(
                    "Workspace file '{relative_path}' resolves outside workspace root '{workspace_root}': {resolved_path}"
                ),
                None,
            ),
            Self::NotFile {
                workspace_root,
                relative_path,
                resolved_path,
            } => tagged_defect(
                "WorkspacePathNotFileError",
                format!(
                    "Workspace path '{relative_path}' in '{workspace_root}' is not a file: {resolved_path}"
                ),
                None,
            ),
            Self::Binary {
                workspace_root,
                relative_path,
                ..
            } => tagged_defect(
                "WorkspaceBinaryFileError",
                format!(
                    "Workspace file '{relative_path}' in '{workspace_root}' is binary and cannot be previewed as text."
                ),
                None,
            ),
        }
    }

    /// `ProjectReadFileError` / `ProjectWriteFileError` with `projectFileFailureContext`.
    pub fn to_wire(&self, tag: &str, cwd: &str, relative_path: &str, verb: &str) -> Value {
        let mut error = Map::new();
        error.insert("_tag".into(), json!(tag));
        error.insert("cwd".into(), json!(cwd));
        error.insert("relativePath".into(), json!(relative_path));
        match self {
            Self::Outside(_) | Self::Unknown { .. } => {
                error.insert("failure".into(), json!("workspace_path_outside_root"));
            }
            Self::Operation {
                resolved_path,
                operation_path,
                operation,
                ..
            } => {
                error.insert("failure".into(), json!("operation_failed"));
                error.insert("resolvedPath".into(), json!(resolved_path));
                error.insert("operation".into(), json!(operation));
                error.insert("operationPath".into(), json!(operation_path));
            }
            Self::Escape {
                resolved_root,
                resolved_path,
                ..
            } => {
                error.insert("failure".into(), json!("resolved_path_outside_root"));
                error.insert("resolvedPath".into(), json!(resolved_path));
                error.insert("resolvedWorkspaceRoot".into(), json!(resolved_root));
            }
            Self::NotFile { resolved_path, .. } => {
                error.insert("failure".into(), json!("path_not_file"));
                error.insert("resolvedPath".into(), json!(resolved_path));
            }
            Self::Binary { resolved_path, .. } => {
                error.insert("failure".into(), json!("binary_file"));
                error.insert("resolvedPath".into(), json!(resolved_path));
            }
        }
        error.insert(
            "message".into(),
            json!(format!(
                "Failed to {verb} workspace file '{relative_path}' in '{cwd}'."
            )),
        );
        error.insert("cause".into(), self.defect());
        Value::Object(error)
    }
}

fn is_inside_real_root(real_root: &str, real_path: &str) -> bool {
    let rel = paths::relative(real_root, real_path);
    !(rel.starts_with("../") || rel == ".." || paths::is_absolute(&rel))
}

/// Git recognizes `HEAD` with `commondir`, or `objects` and `refs`, as a repository.
fn is_in_git_folder(absolute: &str) -> std::io::Result<bool> {
    if absolute.split('/').any(is_git_metadata_name) {
        return Ok(true);
    }
    let mut folder = paths::dirname(absolute);
    loop {
        let probe = |name: &str| -> std::io::Result<Option<std::fs::Metadata>> {
            match std::fs::symlink_metadata(paths::join(&[&folder, name])) {
                Ok(meta) => Ok(Some(meta)),
                Err(error) if matches!(error.raw_os_error(), Some(2 | 20)) => Ok(None),
                Err(error) => Err(error),
            }
        };
        let head = probe("HEAD")?;
        let commondir = probe("commondir")?;
        let objects = probe("objects")?;
        let refs = probe("refs")?;
        let dot_git = probe(".git")?;
        if head.is_some() && (commondir.is_some() || (objects.is_some() && refs.is_some())) {
            return Ok(true);
        }
        let parent = paths::dirname(&folder);
        if dot_git.is_some_and(|m| m.is_file()) || parent == folder {
            return Ok(false);
        }
        folder = parent;
    }
}

struct ReadTarget {
    relative_path: String,
    real_target_path: Option<String>,
    outside_root: bool,
}

fn resolve_read_target(
    cwd: &str,
    requested: &str,
    allow_missing: bool,
) -> Result<ReadTarget, FileError> {
    let host_path = if requested.starts_with("~/") || requested.starts_with("~\\") {
        paths::expand_home(requested)
    } else {
        requested.to_owned()
    };
    let op_error = |resolved: &str, operation_path: &str, operation: &'static str, cause: Value| {
        FileError::Operation {
            workspace_root: cwd.to_owned(),
            relative_path: requested.to_owned(),
            resolved_path: resolved.to_owned(),
            operation_path: operation_path.to_owned(),
            operation,
            cause,
        }
    };
    if paths::is_network_path(&host_path)
        && !paths::is_within_root(&paths::resolve(&[&host_path]), &paths::resolve(&[cwd]))
    {
        return Err(FileError::Outside(OutsideRoot {
            relative_path: requested.to_owned(),
        }));
    }
    if paths::is_absolute(&host_path) {
        let absolute = if paths::is_network_path(&host_path) {
            paths::resolve(&[&host_path])
        } else {
            host_path.clone()
        };
        let real = match realpath(&absolute) {
            Ok(real) => Some(real),
            Err(error) if allow_missing && error.raw_os_error() == Some(2) => None,
            Err(error) => {
                return Err(op_error(
                    &absolute,
                    &absolute,
                    "realpath-target",
                    io_defect(&error, "realpath", &absolute),
                ));
            }
        };
        return Ok(ReadTarget {
            relative_path: requested.to_owned(),
            real_target_path: real,
            outside_root: false,
        });
    }
    let (absolute, relative) =
        paths::resolve_within_root(cwd, requested).map_err(FileError::Outside)?;
    let resolved_cwd = paths::resolve(&[cwd]);
    let real_root = match realpath(&resolved_cwd) {
        Ok(real) => real,
        Err(error) if allow_missing && error.raw_os_error() == Some(2) => {
            return Ok(ReadTarget {
                relative_path: relative,
                real_target_path: None,
                outside_root: false,
            });
        }
        Err(error) => {
            return Err(op_error(
                &absolute,
                cwd,
                "realpath-workspace-root",
                io_defect(&error, "realpath", &resolved_cwd),
            ));
        }
    };
    let mut candidate = absolute.clone();
    let (real_target, exists) = loop {
        match realpath(&candidate) {
            Ok(real) => {
                let rest = paths::relative(&candidate, &absolute);
                break (paths::join(&[&real, &rest]), candidate == absolute);
            }
            Err(error) => {
                let defect = io_defect(&error, "realpath", &candidate);
                if !allow_missing || error.raw_os_error() != Some(2) {
                    return Err(op_error(&absolute, &absolute, "realpath-target", defect));
                }
                let exists = match std::fs::symlink_metadata(&candidate) {
                    Ok(_) => true,
                    Err(cause) if cause.raw_os_error() == Some(2) => false,
                    Err(cause) => {
                        return Err(op_error(
                            &absolute,
                            &absolute,
                            "realpath-target",
                            io_defect(&cause, "lstat", &candidate),
                        ));
                    }
                };
                let parent = paths::dirname(&candidate);
                if exists || parent == candidate {
                    return Err(op_error(&absolute, &absolute, "realpath-target", defect));
                }
                candidate = parent;
            }
        }
    };
    let outside_root = !is_inside_real_root(&real_root, &real_target);
    if outside_root && paths::is_network_path(&real_target) {
        return Err(FileError::Escape {
            workspace_root: cwd.to_owned(),
            relative_path: requested.to_owned(),
            resolved_root: real_root,
            resolved_path: real_target,
        });
    }
    Ok(ReadTarget {
        relative_path: relative,
        real_target_path: exists.then_some(real_target),
        outside_root,
    })
}

/// `projects.readFile`.
pub async fn read_file(
    state: &SharedState,
    cwd: &str,
    requested: &str,
    allow_missing: bool,
) -> Result<Value, FileError> {
    let target = resolve_read_target(cwd, requested, allow_missing)?;
    let absent = json!({
        "relativePath": target.relative_path,
        "contents": "",
        "byteLength": 0,
        "truncated": false,
        "exists": false,
    });
    let Some(real) = target.real_target_path.clone() else {
        return Ok(absent);
    };
    if is_server_internal_path(state, &real) {
        return Err(FileError::Outside(OutsideRoot {
            relative_path: requested.to_owned(),
        }));
    }
    let (cwd_owned, requested_owned) = (cwd.to_owned(), requested.to_owned());
    let real_for_read = real.clone();
    let result = in_read_lane(move || -> Result<Value, FileError> {
        let cwd = cwd_owned;
        let requested = requested_owned;
        let real = real_for_read;
        let op = |operation: &'static str, cause: Value| FileError::Operation {
            workspace_root: cwd.clone(),
            relative_path: requested.clone(),
            resolved_path: real.clone(),
            operation_path: real.clone(),
            operation,
            cause,
        };
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc_o_nonblock())
            .open(&real)
        {
            Ok(file) => file,
            Err(error) if allow_missing && error.raw_os_error() == Some(2) => return Ok(absent),
            Err(error) => return Err(op("open", io_defect(&error, "open", &real))),
        };
        let stat = file
            .metadata()
            .map_err(|e| op("stat", io_defect(&e, "fstat", &real)))?;
        if !stat.is_file() {
            return Err(FileError::NotFile {
                workspace_root: cwd.clone(),
                relative_path: requested.clone(),
                resolved_path: real.clone(),
            });
        }
        let to_read = stat.len().min(PROJECT_READ_FILE_MAX_BYTES) as usize;
        let mut buffer = vec![0u8; to_read];
        let mut offset = 0;
        while offset < to_read {
            match file.read(&mut buffer[offset..]) {
                Ok(0) => break,
                Ok(n) => offset += n,
                Err(error) => return Err(op("read", io_defect(&error, "read", &real))),
            }
        }
        buffer.truncate(offset);
        let truncated = stat.len() > PROJECT_READ_FILE_MAX_BYTES;
        let binary = || FileError::Binary {
            workspace_root: cwd.clone(),
            relative_path: requested.clone(),
            resolved_path: real.clone(),
        };
        if buffer.contains(&0) {
            return Err(binary());
        }
        let contents = match std::str::from_utf8(&buffer) {
            Ok(text) => text,
            // Streaming decode drops a character the byte limit split.
            Err(error) if truncated && error.error_len().is_none() => {
                std::str::from_utf8(&buffer[..error.valid_up_to()]).expect("valid prefix")
            }
            Err(_) => return Err(binary()),
        };
        let contents = contents.strip_prefix(UTF8_BOM).unwrap_or(contents);
        let mut result = json!({
            "relativePath": target.relative_path,
            "contents": contents,
            "byteLength": if truncated { stat.len() } else { offset as u64 },
            "truncated": truncated,
        });
        if target.outside_root {
            result["readOnly"] = json!(true);
        }
        Ok(result)
    })
    .await;
    result.unwrap_or_else(|| {
        Err(FileError::Operation {
            workspace_root: cwd.to_owned(),
            relative_path: requested.to_owned(),
            resolved_path: real.clone(),
            operation_path: real.clone(),
            operation: "read",
            cause: tagged_defect(
                "TimeoutError",
                "Operation timed out after '10 seconds'",
                None,
            ),
        })
    })
}

fn resolve_write_target(cwd: &str, requested: &str) -> Result<(String, String), FileError> {
    let (absolute, relative) =
        paths::resolve_within_root(cwd, requested).map_err(FileError::Outside)?;
    let resolved_cwd = paths::resolve(&[cwd]);
    let op = |resolved: &str, operation_path: &str, operation: &'static str, cause: Value| {
        FileError::Operation {
            workspace_root: cwd.to_owned(),
            relative_path: requested.to_owned(),
            resolved_path: resolved.to_owned(),
            operation_path: operation_path.to_owned(),
            operation,
            cause,
        }
    };
    let real_root = realpath(&resolved_cwd).map_err(|e| {
        op(
            &absolute,
            cwd,
            "realpath-workspace-root",
            io_defect(&e, "realpath", &resolved_cwd),
        )
    })?;
    let rel_host = paths::relative(cwd, &absolute);
    let segments: Vec<&str> = rel_host.split('/').collect();
    let mut real_target = None;
    for depth in (1..=segments.len()).rev() {
        let mut parts = vec![real_root.as_str()];
        parts.extend(&segments[..depth]);
        let candidate = paths::join(&parts);
        match realpath(&candidate) {
            Ok(real) => {
                let mut rest = vec![real.as_str()];
                rest.extend(&segments[depth..]);
                real_target = Some(paths::join(&rest));
                break;
            }
            Err(error) => {
                let exists = std::fs::symlink_metadata(&candidate).is_ok();
                if error.raw_os_error() != Some(2) || exists {
                    return Err(op(
                        &absolute,
                        &absolute,
                        "realpath-target",
                        io_defect(&error, "realpath", &candidate),
                    ));
                }
            }
        }
    }
    let real_target = real_target.unwrap_or_else(|| {
        let mut parts = vec![real_root.as_str()];
        parts.extend(&segments);
        paths::join(&parts)
    });
    let mut named = vec![real_root.as_str()];
    named.extend(&segments);
    let named = paths::join(&named);
    let in_git = |checked: &str| {
        is_in_git_folder(checked).map_err(|e| {
            op(
                &real_target,
                checked,
                "stat",
                io_defect(&e, "lstat", checked),
            )
        })
    };
    if !is_inside_real_root(&real_root, &real_target) || in_git(&real_target)? || in_git(&named)? {
        return Err(FileError::Escape {
            workspace_root: cwd.to_owned(),
            relative_path: requested.to_owned(),
            resolved_root: real_root,
            resolved_path: real_target,
        });
    }
    Ok((relative, real_target))
}

fn starts_with_utf8_bom(path: &str) -> bool {
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc_o_nofollow() | libc_o_nonblock())
        .open(path)
    else {
        return false;
    };
    let mut buffer = [0u8; 3];
    matches!(file.read(&mut buffer), Ok(3)) && buffer == [0xef, 0xbb, 0xbf]
}

/// `projects.writeFile` (`Ok(replaced_existing)` alongside the result).
pub async fn write_file(
    state: &SharedState,
    cwd: &str,
    requested: &str,
    contents: &str,
) -> Result<(Value, bool), FileError> {
    super::known::assert_contains(state, cwd)
        .await
        .map_err(|cause| FileError::Unknown {
            cwd: cwd.to_owned(),
            cause,
        })?;
    let (relative, real) = resolve_write_target(cwd, requested)?;
    let replaces = std::path::Path::new(&real).exists();
    let keeps_bom = replaces && !contents.starts_with(UTF8_BOM) && starts_with_utf8_bom(&real);
    let op = |operation_path: &str, operation: &'static str, cause: Value| FileError::Operation {
        workspace_root: cwd.to_owned(),
        relative_path: requested.to_owned(),
        resolved_path: real.clone(),
        operation_path: operation_path.to_owned(),
        operation,
        cause,
    };
    let parent = paths::dirname(&real);
    std::fs::create_dir_all(&parent)
        .map_err(|e| op(&parent, "make-directory", io_defect(&e, "mkdir", &parent)))?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(libc_o_nofollow())
        .open(&real)
        .map_err(|e| op(&real, "write-file", io_defect(&e, "open", &real)))?;
    let mut bytes = Vec::with_capacity(contents.len() + 3);
    if keeps_bom {
        bytes.extend_from_slice(UTF8_BOM.as_bytes());
    }
    bytes.extend_from_slice(contents.as_bytes());
    file.write_all(&bytes)
        .map_err(|e| op(&real, "write-file", io_defect(&e, "write", &real)))?;
    Ok((json!({"relativePath": relative}), replaces))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_headers_like_ts() {
        assert_eq!(
            file_header_mime_type(b"#!/usr/bin/env python3\n"),
            Some("text/x-python")
        );
        assert_eq!(
            file_header_mime_type(b"#!/usr/bin/env -S node --flag\n"),
            Some("text/javascript")
        );
        assert_eq!(
            file_header_mime_type(b"#!/bin/bash\n"),
            Some("text/x-shellscript")
        );
        assert_eq!(file_header_mime_type(b"%PDF-1.4"), Some("application/pdf"));
        assert_eq!(file_header_mime_type(b"plain"), None);
    }

    #[test]
    fn git_metadata_names() {
        assert!(is_git_metadata_name(".git"));
        assert!(is_git_metadata_name(".GIT. "));
        assert!(is_git_metadata_name("git~1"));
        assert!(!is_git_metadata_name(".github"));
    }
}
