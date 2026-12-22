//! Shared wire helpers for this module's RPCs: Node-style `fs` error defects, tagged error
//! causes, replies and scope checks.

use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, Exit};

use crate::auth::{Session, legacy_parent};
use crate::rpc::Reply;

/// libuv's code and description for an errno, as Node formats `fs` errors.
fn errno_text(errno: i32) -> Option<(&'static str, &'static str)> {
    Some(match errno {
        1 => ("EPERM", "operation not permitted"),
        2 => ("ENOENT", "no such file or directory"),
        5 => ("EIO", "i/o error"),
        9 => ("EBADF", "bad file descriptor"),
        13 => ("EACCES", "permission denied"),
        16 => ("EBUSY", "resource busy or locked"),
        17 => ("EEXIST", "file already exists"),
        18 => ("EXDEV", "cross-device link not permitted"),
        20 => ("ENOTDIR", "not a directory"),
        21 => ("EISDIR", "illegal operation on a directory"),
        22 => ("EINVAL", "invalid argument"),
        24 => ("EMFILE", "too many open files"),
        26 => ("ETXTBSY", "text file is busy"),
        27 => ("EFBIG", "file too large"),
        28 => ("ENOSPC", "no space left on device"),
        30 => ("EROFS", "read-only file system"),
        36 => ("ENAMETOOLONG", "name too long"),
        39 => ("ENOTEMPTY", "directory not empty"),
        40 => ("ELOOP", "too many symbolic links encountered"),
        _ => return None,
    })
}

/// Node's `ERRNO: description, syscall 'path'` message for an `fs` failure.
pub fn node_io_message(error: &std::io::Error, syscall: &str, path: &str) -> String {
    match error.raw_os_error().and_then(errno_text) {
        Some((code, text)) => format!("{code}: {text}, {syscall} '{path}'"),
        None => error.to_string(),
    }
}

pub fn errno_code(error: &std::io::Error) -> Option<&'static str> {
    error
        .raw_os_error()
        .and_then(errno_text)
        .map(|(code, _)| code)
}

/// A Node `fs` error as Effect encodes it in a `Defect` field.
pub fn io_defect(error: &std::io::Error, syscall: &str, path: &str) -> Value {
    json!({"name": "Error", "message": node_io_message(error, syscall, path)})
}

/// An `effect/FileSystem` failure as a `Defect`: `PlatformError` around Node's own error.
pub fn platform_defect(error: &std::io::Error, method: &str, syscall: &str, path: &str) -> Value {
    let reason = match errno_code(error) {
        Some("ENOENT") => "NotFound",
        Some("EACCES" | "EPERM") => "PermissionDenied",
        Some("EEXIST") => "AlreadyExists",
        Some("EISDIR" | "ENOTDIR") => "BadResource",
        Some("EBUSY") => "Busy",
        _ => "Unknown",
    };
    json!({
        "name": "PlatformError",
        "message": format!("{reason}: FileSystem.{method} ({path})"),
        "cause": {
            "name": "Error",
            "message": node_io_message(error, syscall, path),
        },
    })
}

/// A plain `Error` defect.
pub fn error_defect(message: impl Into<String>) -> Value {
    json!({"name": "Error", "message": message.into()})
}

/// A tagged server error as a `Defect` cause: its name, its derived message, and its own cause.
pub fn tagged_defect(tag: &str, message: impl Into<String>, cause: Option<Value>) -> Value {
    let mut defect = json!({"name": tag, "message": message.into()});
    if let Some(cause) = cause {
        defect["cause"] = cause;
    }
    defect
}

pub fn success(value: Value) -> Reply {
    Reply::Exit(Exit::Success { value })
}

pub fn fail(error: Value) -> Reply {
    Reply::Exit(Exit::Failure {
        cause: vec![CauseReason::Fail { error }],
    })
}

pub fn die(defect: impl Into<String>) -> Reply {
    Reply::Exit(crate::rpc::die(defect))
}

/// `EnvironmentAuthorizationError` for the first scope `session` lacks.
pub fn require(session: &Session, scopes: &[&str]) -> Option<Reply> {
    let missing = scopes.iter().find(|scope| !session.has_scope(scope))?;
    Some(fail(json!({
        "_tag": "EnvironmentAuthorizationError",
        "message": format!("The authenticated token is missing required scope: {missing}."),
        "requiredScope": legacy_parent(missing),
        "requiredPermission": missing,
    })))
}

/// A required string field, or the schema's decode defect.
pub fn str_field<'a>(payload: &'a Value, key: &str) -> Result<&'a str, Reply> {
    match payload.get(key) {
        Some(Value::String(value)) => Ok(value),
        Some(other) => Err(die(format!(
            "Expected string, got {}\n  at [\"{key}\"]",
            js_repr(other)
        ))),
        None => Err(die(format!("Missing key\n  at [\"{key}\"]"))),
    }
}

/// A required non-blank string field (`TrimmedNonEmptyString`/`NonBlankString`).
pub fn non_blank<'a>(payload: &'a Value, key: &str) -> Result<&'a str, Reply> {
    let value = str_field(payload, key)?;
    if value.trim().is_empty() {
        return Err(die(format!(
            "Expected a non-blank string\n  at [\"{key}\"]"
        )));
    }
    Ok(value)
}

pub fn opt_str<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

pub fn opt_bool(payload: &Value, key: &str) -> Option<bool> {
    payload.get(key).and_then(Value::as_bool)
}

fn js_repr(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::String(s) => format!("{s:?}"),
        other => other.to_string(),
    }
}
