//! `request_secret` (`OrchestratorMcpService.requestSecret`). A pasted `value` is saved as a file
//! as Node's `SecretRequests.savePasted` does; the card for asking the user is not ported.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use hmac::{Hmac, Mac as _};
use serde_json::{Value, json};
use sha2::Sha256;

use super::delegate::{acts_as_caller, latest_active_run, read_runs};
use super::{failure, ok};
use crate::SharedState;
use crate::host::assets::store::hex;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;
use crate::secrets::SecretStore;

pub async fn request(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = acts_as_caller(state, caller).await?;
    let runs = read_runs(state, &thread.thread_id).await?;
    if latest_active_run(&runs)
        .filter(|run| {
            !run["rootNodeId"].is_null()
                && run["providerInstanceId"] == thread.provider_instance_id.as_str()
        })
        .is_none()
    {
        return Err(failure(
            "parent_not_active",
            "Asking for a secret requires an active run owned by this MCP provider session.",
        ));
    }
    let secret_ref = str_field(args, "delivery") == Some("secretRef");
    let value = str_field(args, "value");
    if args.get("fields").is_some() && (value.is_some() || secret_ref) {
        return Err(failure(
            "invalid_request",
            "`fields` values are saved as files. Leave out `value` and `delivery: \"secretRef\"`.",
        ));
    }
    let Some(value) = value else {
        return Err(failure(
            "orchestration_error",
            "request_secret is not available on this server yet.",
        ));
    };
    if secret_ref {
        return Err(failure(
            "invalid_request",
            "A pasted `value` is saved as a file. Leave out `delivery: \"secretRef\"`.",
        ));
    }
    let key = str_field(args, "clientRequestId")
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
    let item = format!("pasted\0{}\0{key}", caller.request_namespace());
    let secrets = state.config.secrets_dir();
    let file = save_pasted(&secrets, &thread.thread_id, &item, value)
        .map_err(|_| failure("orchestration_error", "Could not store the secret."))?;
    ok(json!({"status": "saved", "file": file.to_string_lossy()}))
}

/// `refFor` without the `secret-ref:` prefix: the HMAC of the thread and item, keyed by the hex
/// text of the store's salt.
fn ref_name(secrets: &Path, thread_id: &str, item: &str) -> std::io::Result<String> {
    let salt =
        SecretStore::new(secrets.to_path_buf()).get_or_create_random("secret-request-salt", 32)?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(hex(&salt).as_bytes()).expect("hmac accepts any key length");
    mac.update(format!("{thread_id}\0{item}").as_bytes());
    let mut name = hex(&mac.finalize().into_bytes());
    name.truncate(32);
    Ok(name)
}

/// `savePasted`: a retry with the same key gets the file the first call wrote, unchanged.
fn save_pasted(
    secrets: &Path,
    thread_id: &str,
    item: &str,
    value: &str,
) -> std::io::Result<PathBuf> {
    let dir = secrets.join("files");
    let file = dir.join(ref_name(secrets, thread_id, item)?);
    if file.exists() {
        return Ok(file);
    }
    write_secret_file(&dir, &file, value)?;
    Ok(file)
}

/// `writeSecretFile`: owner-only, written beside the target and renamed into place.
fn write_secret_file(dir: &Path, file: &Path, value: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let mut partial = file.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    match std::fs::remove_file(&partial) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&partial)?
        .write_all(value.as_bytes())?;
    std::fs::rename(&partial, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_secret_keeps_its_first_file() {
        let dir = std::env::temp_dir().join(format!("t3-secret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("secret-request-salt.bin"), [1u8; 32]).unwrap();
        let first = save_pasted(&dir, "thread-1", "pasted\0ns\0k", "one").unwrap();
        let again = save_pasted(&dir, "thread-1", "pasted\0ns\0k", "two").unwrap();
        assert_eq!(first, again);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "one");
        // HMAC-SHA256 keyed by the salt's hex text, as Node's `refFor`.
        assert_eq!(
            first.file_name().unwrap(),
            "bdb10cdefd08e92dc46a9627ae267a2a"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
