//! `t3 app` (`cli/app.ts`): asks the desktop app on this machine to open a project.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::config::{ServerConfig, absolute, expand_home};

use super::parser::Args;
use super::{Failure, Outcome};

const PROTOCOL_VERSION: u8 = 1;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(17);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const ERROR_CODES: [&str; 8] = [
    "invalid-request",
    "renderer-unavailable",
    "environment-unavailable",
    "platform-mismatch",
    "project-create-failed",
    "thread-open-failed",
    "request-timeout",
    "internal-error",
];

fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// `os.tmpdir()`.
fn temp_dir() -> PathBuf {
    let dir = ["TMPDIR", "TMP", "TEMP"].into_iter().find_map(variable);
    dir.map_or_else(|| PathBuf::from("/tmp"), |dir| absolute(Path::new(&dir)))
}

/// `resolveDesktopAppControlAddress`: the socket of the app that uses `state_dir`, which is hashed
/// to stay within the length a socket path may have.
fn socket(state_dir: &Path, temp_dir: &Path, uid: u32) -> PathBuf {
    let hash = Sha256::digest(state_dir.to_string_lossy().as_bytes());
    let name: String = hash[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let folder = format!("t3code-{uid}");
    let path = temp_dir.join(&folder).join(format!("{name}.sock"));
    let longest = if cfg!(target_os = "linux") { 107 } else { 103 };
    if path.as_os_str().len() > longest {
        return Path::new("/tmp").join(folder).join(format!("{name}.sock"));
    }
    path
}

fn is_response(response: &Value, request_id: &str) -> bool {
    let text = |name: &str| {
        let text = response[name].as_str();
        text.is_some_and(|text| !text.is_empty() && text.trim() == text)
    };
    let known_code = || {
        let code = response["code"].as_str();
        code.is_some_and(|code| ERROR_CODES.contains(&code))
    };
    response["version"] == PROTOCOL_VERSION
        && response["requestId"] == request_id
        && match response["ok"].as_bool() {
            Some(true) => text("projectId") && text("threadId"),
            Some(false) => known_code() && text("message"),
            None => false,
        }
}

#[cfg(unix)]
fn send(sockets: &[PathBuf], uid: u32, request: &Value) -> Option<Value> {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::net::UnixStream;
    let (socket, rest) = sockets.split_first()?;
    let folder = std::fs::symlink_metadata(socket.parent()?).ok()?;
    // Another user could answer from a folder that is not private.
    if !folder.is_dir() || folder.uid() != uid || folder.mode() & 0o077 != 0 {
        return None;
    }
    let mut stream = match UnixStream::connect(socket) {
        Ok(stream) => stream,
        Err(error) => {
            use std::io::ErrorKind::{ConnectionRefused, NotFound};
            let absent = matches!(error.kind(), NotFound | ConnectionRefused);
            return absent.then(|| send(rest, uid, request)).flatten();
        }
    };
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    stream.set_write_timeout(Some(RESPONSE_TIMEOUT)).ok()?;
    stream.write_all(format!("{request}\n").as_bytes()).ok()?;
    let mut received = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let left = deadline.checked_duration_since(Instant::now())?;
        stream.set_read_timeout(Some(left)).ok()?;
        let length = stream.read(&mut chunk).ok().filter(|&length| length > 0)?;
        received.extend_from_slice(&chunk[..length]);
        if received.len() > MAX_RESPONSE_BYTES {
            return None;
        }
        if let Some(end) = received.iter().position(|&byte| byte == b'\n') {
            return serde_json::from_slice(&received[..end]).ok();
        }
    }
}

pub fn run(args: &Args) -> Outcome {
    if variable("SSH_CONNECTION").is_some() || variable("SSH_TTY").is_some() {
        return Err(Failure::error(
            "DesktopAppSshUnsupportedError",
            "`t3 app` only controls a desktop app on the same machine. It cannot run over SSH.",
        ));
    }
    let only_default_home = args.text("base-dir").is_none()
        && variable("T3CODE_HOME").is_none_or(|home| home.trim().is_empty());
    let base_dir = ServerConfig::base_dir_from(args.owned("base-dir"))?;
    let root = match args.text("path") {
        Some(path) => absolute(&expand_home(path)?),
        None => absolute(Path::new(".")),
    };
    let root = root.to_string_lossy().into_owned();
    let uid = nix::unistd::Uid::current().as_raw();
    let temp_dir = temp_dir();
    let sockets: Vec<PathBuf> = ["userdata", "dev"]
        .into_iter()
        .take(if only_default_home { 2 } else { 1 })
        .map(|state| socket(&base_dir.join(state), &temp_dir, uid))
        .collect();
    let request_id = uuid::Uuid::new_v4().to_string();
    let platform = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let request = json!({
        "version": PROTOCOL_VERSION,
        "requestId": request_id,
        "type": "open-workspace",
        "workspaceRoot": root,
        "platform": platform,
    });
    let response = send(&sockets, uid, &request)
        .filter(|response| is_response(response, &request_id))
        .ok_or_else(|| {
            Failure::error(
                "DesktopAppUnreachableError",
                "Could not reach the T3 Code desktop app. Start or update the desktop app on this machine, then run `t3 app` again. A running T3 Code server is not enough.",
            )
        })?;
    if response["ok"] == false {
        let code = response["code"].as_str().unwrap_or_default();
        return Err(Failure::error(
            "DesktopAppRequestFailedError",
            format!("T3 Code could not open {root} ({code})."),
        ));
    }
    println!("Opened {root} in T3 Code.");
    Ok(())
}
