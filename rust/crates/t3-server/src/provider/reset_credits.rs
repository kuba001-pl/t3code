//! Banked usage resets an account can redeem (`claudeResetCredits.ts`,
//! `resetCreditCoordinator.ts`, the drivers' `consumeResetCredit`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::status::{Status, cached_snapshot};
use super::{claude, codex_home, codex_launch};
use crate::orchestration::str_field;
use crate::time::{format_iso, now_ms, parse_iso};

const API_BASE: &str = "https://api.anthropic.com";
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const CLAIM_TIMEOUT: Duration = Duration::from_secs(25);
/// Bounds the wait, so a hung app-server cannot hold the account's lock.
const CODEX_TIMEOUT: Duration = Duration::from_secs(20);

static GRANT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("^[a-z0-9_-]{1,40}$").expect("grant id"));
static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$")
        .expect("timestamp")
});

/// `RESET_KINDS`, in the order they are offered.
const KINDS: [(&str, &str, &str); 4] = [
    ("session", "5-hour reset", "Refills your 5-hour limit."),
    ("weekly", "Weekly reset", "Refills your weekly limit."),
    (
        "fable",
        "Fable reset",
        "Refills your Fable allowance and gives back what Fable used on your weekly limit. It doesn't reset your whole week.",
    ),
    (
        "full",
        "Full reset",
        "Refills your 5-hour and weekly limits.",
    ),
];

struct Grant<'a> {
    id: &'a str,
    left: i64,
    ends_at: Option<&'a str>,
    kind: &'static str,
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn is_future(text: &str, now: i64) -> bool {
    let number = |from: usize, to: usize| text[from..to].parse::<i64>().unwrap_or_default();
    TIMESTAMP.is_match(text)
        && number(17, 19) < 60
        && number(8, 10) <= days_in_month(number(0, 4), number(5, 7))
        && parse_iso(text).is_some_and(|at| at > now)
}

/// A grant that can be used now; `None` for a paused, spent-out or malformed one.
fn live_grant(raw: &Value, now: i64) -> Option<Grant<'_>> {
    let flag = |key: &str| match raw.get(key) {
        None => Some(false),
        Some(value) => value.as_bool(),
    };
    let id = str_field(raw, "id").filter(|id| GRANT_ID.is_match(id))?;
    let left = raw["resets_left"]
        .as_f64()
        .filter(|left| left.fract() == 0.0 && *left >= 0.0)? as i64;
    let ends_at = match raw.get("ends_at") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_str()?),
    };
    let clears = match raw.get("clears") {
        None => &[][..],
        Some(value) => value.as_array()?.as_slice(),
    };
    let (paused, usable) = (flag("paused")?, flag("usable_now")?);
    let gives_back_weekly = flag("gives_back_weekly")?;
    if paused || !usable || !ends_at.is_none_or(|at| is_future(at, now)) {
        return None;
    }
    let declared = KINDS
        .iter()
        .map(|(kind, ..)| *kind)
        .find(|kind| *kind != "fable" && raw["type"] == *kind);
    let session = clears.iter().any(|limit| limit == "five_hour");
    let other = clears.iter().any(|limit| limit != "five_hour");
    let kind = match (gives_back_weekly, declared) {
        (true, _) => "fable",
        (_, Some(kind)) => kind,
        _ if session && !other => "session",
        _ if other && !session => "weekly",
        _ => "full",
    };
    Some(Grant {
        id,
        left,
        ends_at,
        kind,
    })
}

/// `claudeResetCreditsToContract`.
fn claude_credits(block: &Value, now: i64) -> Option<Value> {
    if block["eligible"] != true {
        return None;
    }
    let next_id = match block.get("next_grant_id") {
        None | Some(Value::Null) => None,
        Some(id) => Some(id.as_str()?),
    };
    let grants = match block.get("grants") {
        None => &[][..],
        Some(grants) => grants.as_array()?.as_slice(),
    };
    let live: Vec<Grant> = grants
        .iter()
        .filter_map(|raw| live_grant(raw, now))
        .collect();
    let expires = |grant: &Grant| grant.ends_at.and_then(parse_iso).map(format_iso);
    let Some(next) = live.iter().find(|grant| Some(grant.id) == next_id) else {
        return Some(json!({"availableCount": 0}));
    };
    let total = |kind: Option<&str>| -> i64 {
        let counted = live
            .iter()
            .filter(|grant| kind.is_none_or(|kind| grant.kind == kind));
        counted.map(|grant| grant.left).sum()
    };
    let options = KINDS.iter().filter_map(|(kind, label, description)| {
        let target = live
            .iter()
            .find(|grant| grant.kind == *kind && grant.left > 0)?;
        let mut option = json!({"creditId": target.id, "label": label,
            "description": description, "availableCount": total(Some(kind))});
        if let Some(at) = expires(target) {
            option["expiresAt"] = json!(at);
        }
        Some(option)
    });
    let options: Vec<Value> = options.collect();
    let mut credits = Map::new();
    credits.insert("availableCount".into(), json!(total(None)));
    if let Some(at) = expires(next) {
        credits.insert("nextExpiresAt".into(), json!(at));
    }
    credits.insert("nextCreditId".into(), json!(next.id));
    credits.insert("options".into(), json!(options));
    Some(Value::Object(credits))
}

/// Where one Claude instance keeps its sign-in.
struct ClaudeHome {
    config_dir: PathBuf,
    account_file: PathBuf,
}

impl ClaudeHome {
    fn of(launch: &claude::Launch) -> Option<Self> {
        let own = launch
            .env
            .iter()
            .rev()
            .find(|(name, _)| name == "CLAUDE_CONFIG_DIR")
            .map(|(_, dir)| dir.clone())
            .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok())
            .map(|dir| dir.trim().to_owned())
            .filter(|dir| !dir.is_empty());
        let home = PathBuf::from(std::env::var_os("HOME")?);
        Some(match own {
            Some(dir) => {
                let config_dir = std::path::absolute(dir).ok()?;
                Self {
                    account_file: config_dir.join(".claude.json"),
                    config_dir,
                }
            }
            None => Self {
                config_dir: home.join(".claude"),
                account_file: home.join(".claude.json"),
            },
        })
    }

    /// `readAccessToken`. macOS keeps it in the keychain, which T3 does not read.
    async fn token(&self) -> Result<Option<String>, ()> {
        if cfg!(target_os = "macos") {
            return Ok(None);
        }
        let read = read_json(&self.config_dir.join(".credentials.json")).await?;
        let sign_in = optional(&read, "claudeAiOauth", Value::is_object)?;
        let token = optional(sign_in, "accessToken", Value::is_string)?;
        Ok(trimmed(token))
    }

    async fn organization(&self) -> Result<Option<String>, ()> {
        let read = read_json(&self.account_file).await?;
        let account = optional(&read, "oauthAccount", Value::is_object)?;
        let organization = optional(account, "organizationUuid", Value::is_string)?;
        Ok(trimmed(organization))
    }
}

/// A missing file reads as an empty object.
async fn read_json(path: &Path) -> Result<Value, ()> {
    let text = match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(_) => return Err(()),
    };
    serde_json::from_str::<Value>(&text)
        .ok()
        .filter(Value::is_object)
        .ok_or(())
}

fn optional<'a>(
    of: &'a Value,
    key: &str,
    is_valid: impl Fn(&Value) -> bool,
) -> Result<&'a Value, ()> {
    match of.get(key) {
        None => Ok(&Value::Null),
        Some(value) if is_valid(value) => Ok(value),
        Some(_) => Err(()),
    }
}

fn trimmed(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// `readClaudeOrganizationId`, once the user allowed reading Claude's sign-in.
pub(super) async fn claude_organization(
    instance: &Value,
    launch: &claude::Launch,
) -> Option<String> {
    if instance["usageAccess"] != "allowed" {
        return None;
    }
    ClaudeHome::of(launch)?.organization().await.ok().flatten()
}

fn client() -> Option<&'static reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| reqwest::Client::builder().build().ok())
        .as_ref()
}

fn with_headers(
    request: reqwest::RequestBuilder,
    token: &str,
    version: &str,
) -> reqwest::RequestBuilder {
    request
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header(
            "user-agent",
            format!("claude-cli/{version} (external, cli)"),
        )
}

/// `readClaudeResetCredits`, once the user allowed reading Claude's sign-in.
pub(super) async fn read_claude(
    instance: &Value,
    launch: &claude::Launch,
    version: &str,
) -> Option<Value> {
    if instance["usageAccess"] != "allowed" {
        return None;
    }
    let read = async {
        let token = ClaudeHome::of(launch)?.token().await.ok()??;
        let url = format!("{API_BASE}/api/oauth/usage?cedar_ember=1&skip_spend=1");
        let request = with_headers(client()?.get(url), &token, version);
        let response = request.send().await.ok()?.error_for_status().ok()?;
        let body: Value = serde_json::from_slice(&response.bytes().await.ok()?).ok()?;
        claude_credits(&body["cedar_ember"], now_ms())
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok()?
}

/// A redemption that did not end in an outcome. Unanswered ones are asked again under the same id.
struct Failure {
    settled: bool,
    detail: &'static str,
}

fn settled(detail: &'static str) -> Failure {
    Failure {
        settled: true,
        detail,
    }
}

fn unsettled(detail: &'static str) -> Failure {
    Failure {
        settled: false,
        detail,
    }
}

/// `consumeClaudeResetCredit`.
async fn consume_claude(
    home: &ClaudeHome,
    version: &str,
    grant: &str,
    request_id: &str,
) -> Result<&'static str, Failure> {
    const FAILED: &str = "Claude could not redeem the reset.";
    const SIGNED_OUT: &str = "Sign in to Claude again to redeem resets.";
    if !GRANT_ID.is_match(grant) {
        return Err(settled("Claude returned a malformed reset credit."));
    }
    let token = home
        .token()
        .await
        .map_err(|()| settled("Claude could not read its login."))?;
    let organization = home
        .organization()
        .await
        .map_err(|()| settled("Claude could not read its account."))?;
    let (Some(token), Some(organization)) = (token, organization) else {
        return Err(settled(SIGNED_OUT));
    };
    let organization = crate::auth::encode_uri_component(&organization);
    let url = format!("{API_BASE}/api/organizations/{organization}/reset_rate_limits");
    let request = client()
        .ok_or(unsettled(FAILED))?
        .post(url)
        .json(&json!({"program": "cedar_ember", "grant_id": grant, "request_id": request_id}));
    let sent = with_headers(request, &token, version).send();
    let response = match tokio::time::timeout(CLAIM_TIMEOUT, sent).await {
        Ok(Ok(response)) => response,
        _ => return Err(unsettled(FAILED)),
    };
    match response.status().as_u16() {
        429 => {
            return Err(settled("Claude is rate limiting resets. Try again soon."));
        }
        401 | 403 => return Err(settled(SIGNED_OUT)),
        status if !(200..300).contains(&status) => return Err(unsettled(FAILED)),
        _ => {}
    }
    let body = match tokio::time::timeout(CLAIM_TIMEOUT, response.bytes()).await {
        Ok(Ok(body)) => serde_json::from_slice::<Value>(&body).unwrap_or_default(),
        _ => return Err(unsettled(FAILED)),
    };
    match str_field(&body, "result") {
        Some("reset") => Ok("reset"),
        Some("not_limited") => Ok("nothingToReset"),
        Some("already_used") => Ok("alreadyRedeemed"),
        Some("ineligible") => Ok("noCredit"),
        Some("cooldown") => Err(settled("Claude resets are cooling down. Try again later.")),
        Some("unavailable") => Err(unsettled(
            "Claude could not confirm the reset. If you are still limited in a moment, try again.",
        )),
        _ => Err(unsettled(FAILED)),
    }
}

async fn consume_codex(instance: &Value, request_id: &str) -> Result<&'static str, Failure> {
    const FAILED: Failure = Failure {
        settled: false,
        detail: "Codex could not redeem the reset credit.",
    };
    let launch = codex_launch::launch(instance);
    let ask = async {
        let cwd = std::env::current_dir().ok()?;
        let (client, _inbound) = launch.spawn(&cwd, "codex reset").await.ok()?;
        let answer = async {
            super::status_codex::initialize(&client).await.ok()?;
            client
                .request(
                    "account/rateLimitResetCredit/consume",
                    json!({"idempotencyKey": request_id}),
                )
                .await
                .ok()
        };
        let answer = tokio::time::timeout(CODEX_TIMEOUT, answer).await;
        client.kill().await;
        answer.ok()?
    };
    let answer = ask.await.ok_or(FAILED)?;
    ["reset", "nothingToReset", "noCredit", "alreadyRedeemed"]
        .into_iter()
        .find(|outcome| answer["outcome"] == *outcome)
        .ok_or(FAILED)
}

/// The request id of a redemption still without an outcome, per sign-in directory: instances
/// sharing a sign-in share its credits.
fn pending_of(account: PathBuf) -> Arc<tokio::sync::Mutex<Option<String>>> {
    type Pending = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<Option<String>>>>>;
    static PENDING: LazyLock<Pending> = LazyLock::new(Mutex::default);
    super::lock(&PENDING).entry(account).or_default().clone()
}

/// The driver's `consumeResetCredit`; `None` when it banks none.
pub(crate) async fn redeem(
    status: &Status,
    instance_id: &str,
    credit: Option<&str>,
) -> Option<Result<&'static str, String>> {
    let instance = status.instance_entry(instance_id);
    let usage = || {
        let snapshot = cached_snapshot(status.caches_dir().as_path(), instance_id);
        snapshot.unwrap_or_default()
    };
    let name;
    let redeemed = match str_field(&instance, "driver")? {
        "claudeAgent" => {
            name = "Claude";
            let snapshot = usage();
            let credits = &snapshot["usageLimits"]["resetCredits"];
            let offered = |id: &&str| {
                let options = credits["options"].as_array();
                options.is_some_and(|options| options.iter().any(|o| o["creditId"] == **id))
            };
            let grant = match credit {
                None => str_field(credits, "nextCreditId"),
                Some(id) => Some(id).filter(offered),
            };
            let version = str_field(&snapshot, "version").filter(|version| !version.is_empty());
            let home = ClaudeHome::of(&claude::launch_base(&instance));
            if let (Some(grant), Some(version), Some(home)) = (grant, version, home) {
                let pending = pending_of(home.config_dir.clone());
                let mut pending = pending.lock().await;
                let id = pending.get_or_insert_with(new_id).clone();
                let answer = consume_claude(&home, version, grant, &id).await;
                if answer
                    .as_ref()
                    .map_or_else(|failure| failure.settled, |_| true)
                {
                    *pending = None;
                }
                answer
            } else {
                Ok("noCredit")
            }
        }
        "codex" if !super::codex_managed::is_managed(&instance) => {
            name = "Codex";
            let layout = codex_home::Layout::of(&instance);
            let pending = pending_of(layout.effective.unwrap_or(layout.shared));
            let mut pending = pending.lock().await;
            let id = pending.get_or_insert_with(new_id).clone();
            let answer = consume_codex(&instance, &id).await;
            if answer.is_ok() {
                *pending = None;
            }
            answer
        }
        _ => return None,
    };
    let outcome = match redeemed {
        Ok(outcome) => outcome,
        Err(failure) => return Some(Err(failure.detail.to_owned())),
    };
    let checked_at = |snapshot: &Value| snapshot["usageLimits"]["checkedAt"].clone();
    let before = checked_at(&usage());
    let mut wait = Duration::from_secs(1);
    // A failed read republishes the windows from before the reset, so it is tried again shortly.
    for attempt in 0..4 {
        if attempt > 0 {
            tokio::time::sleep(wait).await;
            wait *= 2;
        }
        super::claude_probe::forget_answer(instance_id);
        status.refresh_only(Some(instance_id)).await;
        let snapshot = usage();
        let limits = &snapshot["usageLimits"];
        let is_fresh = !limits.is_null()
            && checked_at(&snapshot) != before
            && limits["unavailable"]["reason"] != "probeFailed";
        if outcome != "reset" || is_fresh {
            return Some(Ok(outcome));
        }
    }
    Some(Err(format!(
        "The reset was applied, but {name} could not confirm the new limits. Refresh to check."
    )))
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}
