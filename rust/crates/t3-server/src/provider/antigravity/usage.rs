//! The account's quota (`antigravityUsageLimits.ts`): `agy usage --json`, run on a copy of the
//! instance's sign-in because that command ignores `GEMINI_HOME`.

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;

use super::super::status::sorted_windows;
use super::super::status_flavors::compare_versions;
use super::profile;
use super::runtime::Instance;
use crate::time::now_iso;

/// The first release with `agy usage`.
const FIRST_VERSION: &str = "1.5.22";
const SIGN_IN: &str = "Sign in with Google to see Antigravity limits.";
const FAILED: &str = "Could not read Antigravity limits. Refresh provider status to retry.";

fn token(profile: &Path) -> PathBuf {
    profile
        .join("antigravity-acp")
        .join("antigravity-oauth-token")
}

fn copied_token(profile: &Path) -> PathBuf {
    profile.join("usage-home/.gemini/antigravity-cli/antigravity-oauth-token")
}

fn unavailable(checked_at: &str, reason: &str, message: Option<&str>) -> Value {
    let mut unavailable = json!({"reason": reason});
    if let Some(message) = message {
        unavailable["message"] = json!(message);
    }
    json!({"checkedAt": checked_at, "windows": [], "unavailable": unavailable})
}

/// Only the address is read, so that one account is one across machines and instances.
pub(super) fn account_email(profile: &Path) -> Option<String> {
    let text = fs::read_to_string(token(profile)).ok()?;
    let token: Value = serde_json::from_str(&text).ok()?;
    let email = token["id_token_email"].as_str()?.trim();
    (!email.is_empty()).then(|| email.to_owned())
}

/// Sign-out removes the copy with the sign-in itself.
pub(super) fn clear(profile: &Path) {
    let _ = fs::remove_file(copied_token(profile));
}

/// `antigravityUsageOutputToLimits`: groups such as Gemini and Claude/GPT are metered apart.
fn limits(output: &str, checked_at: &str) -> Value {
    let failed = || unavailable(checked_at, "probeFailed", Some(FAILED));
    let Ok(output) = serde_json::from_str::<Value>(output.trim()) else {
        return failed();
    };
    let is_text = |value: &Value| value.is_null() || value.is_string();
    let groups = output["command"]["data"]["groups"].as_array();
    let Some(groups) = groups.filter(|groups| {
        output["status"] == "SUCCESS"
            && output["command"]["name"] == "usage"
            && groups.iter().all(|group| {
                is_text(&group["name"])
                    && (group["buckets"].is_null() || group["buckets"].is_array())
                    && group["buckets"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .all(|bucket| {
                            bucket["id"].is_string()
                                && ["name", "window", "reset_time"]
                                    .iter()
                                    .all(|key| is_text(&bucket[key]))
                                && (bucket["remaining_fraction"].is_null()
                                    || bucket["remaining_fraction"].is_number())
                        })
            })
    }) else {
        return failed();
    };
    let named = |value: &Value, other: &str| {
        let name = value.as_str().unwrap_or_default().trim();
        if name.is_empty() { other } else { name }.to_owned()
    };
    let mut windows = Vec::new();
    for group in groups {
        for bucket in group["buckets"].as_array().into_iter().flatten() {
            let Some(left) = bucket["remaining_fraction"].as_f64() else {
                continue;
            };
            let window = match bucket["window"].as_str() {
                Some("5h") => Some(("session", "5-hour", 5 * 60)),
                Some("weekly") => Some(("weekly", "Weekly", 7 * 24 * 60)),
                _ => None,
            };
            let label = window.map_or_else(
                || named(&bucket["name"], "Quota"),
                |(_, label, _)| label.to_owned(),
            );
            let used = super::super::status_cursor::clamp_percent((1.0 - left) * 100.0);
            let mut entry = json!({"id": bucket["id"],
                "kind": window.map_or("other", |(kind, ..)| kind),
                "label": format!("{} · {label}", named(&group["name"], "Antigravity")),
                "usedPercent": used});
            // An untouched bucket names 1970: its window has not started.
            let reset = bucket["reset_time"]
                .as_str()
                .and_then(crate::time::parse_iso);
            if let Some(reset) = reset.filter(|reset| *reset > 0) {
                entry["resetsAt"] = json!(crate::time::format_iso(reset));
            }
            if let Some((_, _, minutes)) = window {
                entry["windowDurationMins"] = json!(minutes);
            }
            windows.push(entry);
        }
    }
    if windows.is_empty() {
        let message = "Antigravity did not return usable quota information.";
        return unavailable(checked_at, "probeFailed", Some(message));
    }
    json!({"checkedAt": checked_at, "windows": sorted_windows(windows)})
}

async fn read(instance: &Instance) -> Result<Value, std::io::Error> {
    let checked_at = now_iso();
    let unsupported = |message: Option<&str>| unavailable(&checked_at, "unsupported", message);
    let update = format!("Update Antigravity to {FIRST_VERSION} or newer to see limits.");
    // API keys and Agent Platform have no account quota.
    if !instance.auth.uses_browser() {
        return Ok(unsupported(None));
    }
    let (token, copy) = (token(&instance.profile), copied_token(&instance.profile));
    let has_token = token.try_exists()?;
    if !has_token {
        clear(&instance.profile);
        // For Gemini Enterprise agy reports buckets that ignore the shared quota pool.
        if instance.auth.method != "oauth-personal" {
            return Ok(unsupported(Some(SIGN_IN)));
        }
    }
    let lease = instance
        .installation
        .acquire(&instance.binary, &instance.env)
        .await
        .map_err(|error| std::io::Error::other(error.detail))?;
    let version = lease.executable.version.as_deref();
    if version.is_some_and(|version| compare_versions(version, FIRST_VERSION).is_lt()) {
        return Ok(unsupported(Some(&update)));
    }
    let home = instance.profile.join("usage-home");
    if let Some(folder) = copy.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    if has_token {
        // Copied every time: the read follows the sign-in of now, not of an older account.
        fs::copy(&token, &copy)?;
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o600))?;
    }
    // Without the file the CLI keeps the sign-in itself, and finds it through the real home.
    let env = profile::usage_env(&instance.env, has_token.then_some(home.as_path()));
    let mut command = tokio::process::Command::new(&lease.executable.path);
    command
        .args(["usage", "--json"])
        .current_dir(&home)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = super::super::child::GroupChild::spawn(&mut command)?;
    let (stdout, stderr) = {
        let child = child.inner();
        (child.stdout.take(), child.stderr.take())
    };
    let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
        return Err(std::io::Error::other("no output"));
    };
    let (mut output, mut errors) = (Vec::new(), Vec::new());
    let (mut stdout, mut stderr) = (stdout.take(256 * 1024), stderr.take(16 * 1024));
    let (read, _) = tokio::join!(
        stdout.read_to_end(&mut output),
        stderr.read_to_end(&mut errors)
    );
    read?;
    drop((stdout, stderr));
    let status = child.inner().wait().await?;
    if status.success() {
        return Ok(limits(&String::from_utf8_lossy(&output), &checked_at));
    }
    let errors = String::from_utf8_lossy(&errors);
    if errors.to_lowercase().contains("please sign in") {
        return Ok(unsupported(Some(SIGN_IN)));
    }
    // An executable that does not tell its version only shows its age here.
    if errors.contains("unexpected argument \"usage\"") {
        return Ok(unsupported(Some(&update)));
    }
    eprintln!("antigravity: Antigravity usage read failed: {status}");
    Ok(unavailable(&checked_at, "probeFailed", Some(FAILED)))
}

pub(super) async fn probe(instance: &Instance) -> Value {
    let read = tokio::time::timeout(Duration::from_secs(30), read(instance)).await;
    match read {
        Ok(Ok(usage)) => usage,
        _ => unavailable(&now_iso(), "probeFailed", Some(FAILED)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_are_metered_apart_and_an_untouched_window_has_no_reset() {
        let output = json!({"status": "SUCCESS", "command": {"name": "usage", "data": {"groups": [
            {"name": "Gemini", "buckets": [
                {"id": "g5", "window": "5h", "remaining_fraction": 0.25,
                    "reset_time": "2026-12-24T12:00:00Z"},
                {"id": "gw", "window": "weekly", "remaining_fraction": 1,
                    "reset_time": "1970-01-01T00:00:00Z"}]},
            {"buckets": [{"id": "x", "name": " Extra ", "remaining_fraction": 0}, {"id": "y"}]}]}}});
        let usage = limits(&output.to_string(), "now");
        let labels: Vec<_> = usage["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|window| (window["label"].as_str(), window["usedPercent"].as_i64()))
            .collect();
        assert_eq!(
            labels,
            [
                (Some("Gemini · 5-hour"), Some(75)),
                (Some("Gemini · Weekly"), Some(0)),
                (Some("Antigravity · Extra"), Some(100)),
            ]
        );
        assert!(usage["windows"][1].get("resetsAt").is_none());
        assert_eq!(limits("{}", "now")["unavailable"]["reason"], "probeFailed");
    }
}
