//! `orchestration.getWorkflowScript` (`workflowScriptQuery.ts`, `workflowFileRead.ts`): a Claude
//! workflow's script, read only from inside `~/.claude/projects`.

use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::workspace::wire::io_defect;

const BYTE_CAP: u64 = 256 * 1024;

fn message(reason: &str) -> &'static str {
    match reason {
        "invalid-path" => "Workflow files must be absolute paths with the expected extension.",
        "root-unavailable" => "Workflow file root unavailable.",
        "not-found" => "Workflow file not found.",
        "outside-root" => "Path is outside the workflow files root.",
        "not-js" => "Resolved file has the wrong extension.",
        "not-regular-file" => "Workflow file is not a regular file.",
        "changed-during-read" => "Workflow file changed between resolution and open.",
        _ => "Workflow file read failed.",
    }
}

fn error(reason: &str, path: &str, cause: Option<Value>) -> Value {
    json!({
        "_tag": "OrchestrationGetWorkflowScriptError",
        "reason": reason,
        "scriptPath": path,
        "cause": crate::workspace::wire::tagged_defect(
            "OrchestrationWorkflowFileError",
            message(reason),
            cause,
        ),
    })
}

fn is_script(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "js")
}

pub fn read(script_path: &str) -> Result<Value, Value> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    read_within(&home.join(".claude").join("projects"), script_path)
}

fn read_within(root: &Path, script_path: &str) -> Result<Value, Value> {
    let path = Path::new(script_path);
    if !path.is_absolute() || !is_script(path) {
        return Err(error("invalid-path", script_path, None));
    }
    let root = std::fs::canonicalize(root).map_err(|cause| {
        let cause = io_defect(&cause, "realpath", &root.to_string_lossy());
        error("root-unavailable", script_path, Some(cause))
    })?;
    let resolved = std::fs::canonicalize(path).map_err(|cause| {
        let cause = io_defect(&cause, "realpath", script_path);
        error("not-found", script_path, Some(cause))
    })?;
    let shown = resolved.to_string_lossy();
    if !resolved.starts_with(&root) {
        return Err(error("outside-root", &shown, None));
    }
    if !is_script(&resolved) {
        return Err(error("not-js", &shown, None));
    }
    let failed = |cause: std::io::Error, call: &str| {
        error("read-failed", &shown, Some(io_defect(&cause, call, &shown)))
    };
    // Without O_NONBLOCK, opening a pipe would wait for its writer.
    let nonblock = i32::try_from(rustix::fs::OFlags::NONBLOCK.bits()).unwrap_or_default();
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nonblock)
        .open(&resolved)
        .map_err(|cause| failed(cause, "open"))?;
    let opened = file.metadata().map_err(|cause| failed(cause, "fstat"))?;
    if !opened.is_file() {
        return Err(error("not-regular-file", &shown, None));
    }
    let named = std::fs::symlink_metadata(&resolved).map_err(|cause| failed(cause, "lstat"))?;
    if (opened.ino(), opened.dev()) != (named.ino(), named.dev()) {
        return Err(error("changed-during-read", &shown, None));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(BYTE_CAP)
        .read_to_end(&mut bytes)
        .map_err(|cause| failed(cause, "read"))?;
    let truncated = opened.len() > BYTE_CAP;
    if truncated {
        // The cap may have cut a character in two; the part of it is left out.
        if let Err(cut) = std::str::from_utf8(&bytes)
            && cut.error_len().is_none()
        {
            bytes.truncate(cut.valid_up_to());
        }
    }
    Ok(json!({
        "scriptPath": shown,
        "contents": String::from_utf8_lossy(&bytes),
        "truncated": truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::read_within;

    #[test]
    fn only_scripts_really_inside_the_root_are_read() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("projects");
        std::fs::create_dir_all(root.join("a")).unwrap();
        let outside = home.path().join("secret.js");
        std::fs::write(&outside, "secret").unwrap();
        std::fs::write(root.join("a/run.js"), "run").unwrap();
        std::fs::write(root.join("a/run.txt"), "text").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("a/link.js")).unwrap();
        std::os::unix::fs::symlink(root.join("a/run.txt"), root.join("a/text.js")).unwrap();
        let reason = |path: &std::path::Path| {
            read_within(&root, &path.to_string_lossy()).map_or_else(
                |error| error["reason"].as_str().unwrap().to_owned(),
                |script| script["contents"].as_str().unwrap().to_owned(),
            )
        };
        assert_eq!(reason(&root.join("a/run.js")), "run");
        assert_eq!(reason(&root.join("a/link.js")), "outside-root");
        assert_eq!(reason(&root.join("a/text.js")), "not-js");
        assert_eq!(reason(&root.join("a/../../secret.js")), "outside-root");
        assert_eq!(reason(&root.join("a/missing.js")), "not-found");
        assert_eq!(reason(std::path::Path::new("run.js")), "invalid-path");
    }
}
