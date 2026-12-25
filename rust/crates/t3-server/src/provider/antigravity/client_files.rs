//! Files the agent asks T3 for (`AntigravityClientFiles.ts`): only from the thread's folders and
//! its attachments, and only text.

use std::io::{ErrorKind, Read as _};
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

const MAX_BYTES: u64 = 8 * 1024 * 1024;

/// A JSON-RPC error's code and message.
pub(super) type Refused = (i64, String);

/// `path.resolve`: `.` and `..` taken out by name, without a look at the disk.
fn resolve(base: &Path, path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    resolved
}

/// The file behind every link, or `None` when it is outside `roots`.
fn locate(cwd: Option<&Path>, roots: &[PathBuf], path: &str) -> Option<PathBuf> {
    let asked = Path::new(path);
    if !asked.is_absolute() && cwd.is_none() {
        return None;
    }
    let mut candidate = resolve(cwd.unwrap_or(Path::new("/")), asked);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    // The deepest existing folder, so a link above missing ones cannot lead out.
    let real = loop {
        if let Ok(real) = std::fs::canonicalize(&candidate) {
            break missing
                .iter()
                .rev()
                .fold(real, |path, name| path.join(name));
        }
        let absent = std::fs::symlink_metadata(&candidate)
            .is_err_and(|error| matches!(error.kind(), ErrorKind::NotFound));
        let name = candidate.file_name()?.to_owned();
        if !absent || !candidate.pop() {
            return None;
        }
        missing.push(name);
    };
    roots
        .iter()
        .map(|root| std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()))
        .any(|root| real.starts_with(root))
        .then_some(real)
}

/// `readAntigravityClientTextFile`.
pub(super) fn read(
    cwd: Option<&Path>,
    roots: &[PathBuf],
    request: &Value,
) -> Result<Value, Refused> {
    let path = request["path"].as_str().unwrap_or_default();
    let invalid = |message: String| (-32602, message);
    let file = locate(cwd, roots, path)
        .ok_or_else(|| invalid(format!("Path '{path}' is outside the session workspace.")))?;
    let info =
        std::fs::metadata(&file).map_err(|_| (-32002, format!("File '{path}' not found.")))?;
    if !info.is_file() || info.len() > MAX_BYTES {
        return Err(invalid(format!(
            "File '{path}' is not a readable text file under {MAX_BYTES} bytes."
        )));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&file)
        .and_then(|file| file.take(MAX_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| (-32603, format!("Could not read '{path}'.")))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| invalid(format!("File '{path}' is not a UTF-8 text file.")))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if text.contains('\0') {
        return Err(invalid(format!("File '{path}' contains binary data.")));
    }
    let count = |key: &str| {
        let value = request[key].as_u64()?;
        Some(usize::try_from(value).unwrap_or(usize::MAX))
    };
    let (line, limit) = (count("line"), count("limit"));
    if line.is_none() && limit.is_none() {
        return Ok(json!({"content": text}));
    }
    let lines: Vec<&str> = text
        .split('\n')
        .skip(line.unwrap_or(1).saturating_sub(1))
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    Ok(json!({"content": lines.join("\n")}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_only_what_really_is_in_the_folders() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).expect("repo");
        std::fs::write(root.join("a.txt"), "one\ntwo\nthree\n").expect("file");
        std::fs::write(dir.path().join("secret"), "s").expect("secret");
        std::os::unix::fs::symlink(dir.path(), root.join("up")).expect("link");
        let roots = [root.clone()];
        let read = |request: Value| read(Some(&root), &roots, &request);
        assert_eq!(
            read(json!({"path": "a.txt", "line": 2, "limit": 1})),
            Ok(json!({"content": "two"}))
        );
        for path in ["../secret", "up/secret", "up/none/deeper"] {
            assert_eq!(
                read(json!({"path": path})),
                Err((
                    -32602,
                    format!("Path '{path}' is outside the session workspace.")
                ))
            );
        }
        assert_eq!(
            read(json!({"path": "none"})),
            Err((-32002, "File 'none' not found.".into()))
        );
    }
}
