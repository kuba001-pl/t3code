//! `issueTrackers.*` (`IssueTrackerConnections`): the standalone trackers this server offers
//! (Linear, Jira), the credentials connected to them in the server's secret store, the saved
//! extra accounts, and project bindings.

use base64::Engine;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::secrets::SecretStore;
use crate::workspace::wire::{fail, require, success};

const READ: &str = "orchestration:read";
const SETTINGS_WRITE: &str = "settings:write";
const LINEAR_DEFAULT_API_URL: &str = "https://api.linear.app/graphql";
const JIRA_PAGE: usize = 100;
const JIRA_MAX_PAGES: usize = 5;

/// Account checks, credential writes, and removals run one at a time.
fn account_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Each standalone tracker's `standalone` descriptor, in registry order.
fn descriptors() -> Vec<Value> {
    vec![
        json!({
            "tracker": "linear",
            "displayName": "Linear",
            "host": "linear.app",
            "scopeNoun": "team",
            "credential": {
                "label": "Personal API key",
                "helpUrl": "https://linear.app/settings/account/security",
            },
        }),
        json!({
            "tracker": "jira",
            "displayName": "Jira",
            "host": "atlassian.net",
            "scopeNoun": "project",
            "credential": {
                "label": "API token",
                "helpUrl": "https://id.atlassian.com/manage-profile/security/api-tokens",
                "fields": [
                    {"key": "site", "label": "Site", "placeholder": "yourteam.atlassian.net"},
                    {"key": "email", "label": "Account email", "placeholder": "you@example.com"},
                ],
            },
        }),
    ]
}

pub(crate) fn descriptor(tracker: &str) -> Option<Value> {
    descriptors().into_iter().find(|d| d["tracker"] == tracker)
}

/// `issueTrackerSecretName`.
pub(crate) fn secret_name(tracker: &str, account_id: Option<&str>) -> String {
    let kind = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(tracker);
    match account_id {
        None => format!("issue-tracker-{kind}-token"),
        Some(account) => format!("issue-tracker-{kind}-account-{account}-token"),
    }
}

/// A stored credential (`IssueTrackerCredential`).
#[derive(Clone)]
pub(crate) struct Credential {
    pub(crate) token: String,
    pub(crate) fields: Map<String, Value>,
}

/// `encodeIssueTrackerCredential`: the bare token, or `{token, fields}` JSON with fields.
fn encode_credential(credential: &Credential) -> String {
    if credential.fields.is_empty() {
        credential.token.clone()
    } else {
        json!({"token": credential.token, "fields": credential.fields}).to_string()
    }
}

pub(crate) fn decode_credential(bytes: &[u8]) -> Credential {
    let text = String::from_utf8_lossy(bytes).into_owned();
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(stored))
            if stored.get("token").is_some_and(Value::is_string)
                && stored.get("fields").is_some_and(|f| {
                    f.as_object()
                        .is_some_and(|f| f.values().all(Value::is_string))
                }) =>
        {
            Credential {
                token: stored["token"].as_str().unwrap_or_default().to_owned(),
                fields: stored["fields"].as_object().cloned().unwrap_or_default(),
            }
        }
        _ => Credential {
            token: text,
            fields: Map::new(),
        },
    }
}

/// `IssueTrackerError` as a probe reports it.
struct TrackerError {
    tracker: &'static str,
    operation: &'static str,
    reason: &'static str,
    detail: String,
}

impl TrackerError {
    fn new(
        tracker: &'static str,
        operation: &'static str,
        reason: &'static str,
        detail: &str,
    ) -> Self {
        Self {
            tracker,
            operation,
            reason,
            detail: detail.to_owned(),
        }
    }

    /// `trackerDetail`.
    fn detail(&self) -> String {
        let detail = self.detail.trim();
        if detail.is_empty() {
            "The issue tracker request failed.".to_owned()
        } else {
            detail.to_owned()
        }
    }

    fn defect(&self) -> Value {
        json!({
            "message": format!("{} failed in {}: {}", self.tracker, self.operation, self.detail),
            "name": "IssueTrackerError",
        })
    }
}

/// What a probe learned about a credential.
struct Probe {
    account: String,
    workspace: Option<String>,
    scopes: Vec<Value>,
}

pub(crate) fn http() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::http_client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("http client")
    })
}

const LINEAR_VIEWER: &str = "query T3Viewer{viewer{...LinearUser}organization{urlKey}teams(first:250){nodes{id key name}}}fragment LinearUser on User{id name displayName email avatarUrl}";

/// Linear's `T3Viewer` with a personal API key (`LinearApi.viewer`).
async fn probe_linear(token: &str) -> Result<Probe, TrackerError> {
    let fail = |reason, detail: &str| TrackerError::new("linear", "viewer", reason, detail);
    let url = std::env::var("T3CODE_LINEAR_API_URL")
        .unwrap_or_else(|_| LINEAR_DEFAULT_API_URL.to_owned());
    let response = http()
        .post(url)
        .header("authorization", token)
        .header(
            "accept",
            "application/graphql-response+json, application/json",
        )
        .json(&json!({"query": LINEAR_VIEWER, "operationName": "T3Viewer", "variables": {}}))
        .send()
        .await
        .map_err(|_| fail("failed", "Linear could not be reached."))?;
    let status = response.status().as_u16();
    let body: Option<Value> = response.json().await.ok();
    let errors = body
        .as_ref()
        .and_then(|b| b["errors"].as_array().cloned())
        .unwrap_or_default();
    let has_code = |code: &str| errors.iter().any(|e| e["extensions"]["code"] == code);
    if status == 429 || has_code("RATELIMITED") {
        return Err(fail("rate-limited", "Linear's rate limit was reached."));
    }
    if status == 401 || status == 403 || has_code("AUTHENTICATION_ERROR") {
        return Err(fail("unauthenticated", "Linear rejected the API key."));
    }
    let Some(body) = body else {
        return Err(fail(
            "failed",
            &format!("Linear returned HTTP {status} with an unexpected body."),
        ));
    };
    if !errors.is_empty() || !(200..300).contains(&status) {
        let first = errors
            .first()
            .and_then(|e| e["message"].as_str())
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("Linear refused the request.");
        return Err(fail("failed", first));
    }
    let data = &body["data"];
    let viewer = &data["viewer"];
    let Some(id) = viewer["id"].as_str() else {
        return Err(fail("failed", "Linear returned an unexpected body."));
    };
    let name = ["displayName", "name", "email"]
        .iter()
        .find_map(|k| viewer[*k].as_str())
        .unwrap_or(id);
    Ok(Probe {
        account: name.to_owned(),
        workspace: data["organization"]["urlKey"].as_str().map(str::to_owned),
        scopes: data["teams"]["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| json!({"key": t["key"], "name": t["name"]}))
            .collect(),
    })
}

/// `siteOrigin`: a bare team name is an Atlassian Cloud site; only HTTPS origins pass.
pub(crate) fn jira_site_origin(site: &str) -> Option<String> {
    let trimmed = site.trim();
    let named = if !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        format!("{trimmed}.atlassian.net")
    } else {
        trimmed.to_owned()
    };
    let has_scheme = named.find("://").is_some_and(|i| {
        named[..i]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    });
    let url = reqwest::Url::parse(&if has_scheme {
        named.clone()
    } else {
        format!("https://{named}")
    })
    .ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https" || !host.contains('.') {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

async fn jira_get(
    origin: &str,
    email: &str,
    token: &str,
    operation: &'static str,
    path: &str,
) -> Result<Value, TrackerError> {
    let fail = |reason, detail: &str| TrackerError::new("jira", operation, reason, detail);
    let response = http()
        .get(format!("{origin}{path}"))
        .header("accept", "application/json")
        .basic_auth(email, Some(token))
        .send()
        .await
        .map_err(|_| fail("failed", "Jira could not be reached."))?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    if (200..300).contains(&status) {
        return serde_json::from_str(&text)
            .map_err(|_| fail("failed", "Jira returned an unexpected body."));
    }
    let said = serde_json::from_str::<Value>(&text).ok().and_then(|body| {
        let mut messages: Vec<String> = Vec::new();
        for m in body["errorMessages"].as_array().into_iter().flatten() {
            messages.extend(m.as_str().map(str::to_owned));
        }
        for m in body["errors"].as_object().into_iter().flatten() {
            messages.extend(m.1.as_str().map(str::to_owned));
        }
        messages.extend(body["message"].as_str().map(str::to_owned));
        messages
            .into_iter()
            .map(|m| m.trim().to_owned())
            .find(|m| !m.is_empty())
    });
    Err(match status {
        429 => fail("rate-limited", "Jira's rate limit was reached."),
        401 => fail("unauthenticated", "Jira rejected the email or API token."),
        404 => fail(
            "not-found",
            said.as_deref()
                .unwrap_or("Jira has nothing at that address."),
        ),
        403 => fail(
            "failed",
            said.as_deref()
                .unwrap_or("This Jira account is not allowed to do that."),
        ),
        _ => fail(
            "failed",
            &said.unwrap_or_else(|| format!("Jira returned HTTP {status}.")),
        ),
    })
}

/// Jira's `myself` and every project the account sees (`JiraIssueTracker.probeCredential`).
async fn probe_jira(credential: &Credential) -> Result<Probe, TrackerError> {
    let site = credential
        .fields
        .get("site")
        .and_then(Value::as_str)
        .unwrap_or("");
    let email = credential
        .fields
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let Some(origin) = jira_site_origin(site) else {
        return Err(TrackerError::new(
            "jira",
            "myself",
            "unauthenticated",
            "Enter the Jira site as yourteam.atlassian.net.",
        ));
    };
    if email.is_empty() {
        return Err(TrackerError::new(
            "jira",
            "myself",
            "unauthenticated",
            "Enter the Jira account's email.",
        ));
    }
    let token = credential.token.as_str();
    let myself = jira_get(&origin, &email, token, "myself", "/rest/api/3/myself");
    let projects = async {
        let mut items: Vec<Value> = Vec::new();
        for page in 0..JIRA_MAX_PAGES {
            let path = format!(
                "/rest/api/3/project/search?startAt={}&maxResults={JIRA_PAGE}&orderBy=name",
                page * JIRA_PAGE
            );
            let batch = jira_get(&origin, &email, token, "projects", &path).await?;
            let values = batch["values"].as_array().cloned().unwrap_or_default();
            let done = values.len() < JIRA_PAGE;
            items.extend(values);
            if done {
                break;
            }
        }
        Ok::<_, TrackerError>(items)
    };
    let (me, projects) = tokio::join!(myself, projects);
    let (me, projects) = (me?, projects?);
    let pick = |key: &str| {
        me[key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Ok(Probe {
        account: pick("displayName")
            .or_else(|| pick("emailAddress"))
            .unwrap_or_else(|| me["accountId"].as_str().unwrap_or_default().to_owned()),
        workspace: reqwest::Url::parse(&origin)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned)),
        scopes: projects
            .iter()
            .filter(|p| {
                p["key"].as_str().is_some_and(|k| !k.trim().is_empty())
                    && p["name"].as_str().is_some_and(|n| !n.trim().is_empty())
            })
            .map(|p| json!({"key": p["key"], "name": p["name"]}))
            .collect(),
    })
}

async fn probe(tracker: &str, credential: &Credential) -> Result<Probe, TrackerError> {
    match tracker {
        "linear" => probe_linear(&credential.token).await,
        _ => probe_jira(credential).await,
    }
}

/// `disconnected`: a tracker (or one of its accounts) with no verified credential.
fn disconnected(descriptor: &Value, account_id: Option<&str>) -> Value {
    let mut connection = descriptor.clone();
    if let Some(account_id) = account_id {
        connection["accountId"] = json!(account_id);
    }
    connection["connected"] = json!(false);
    connection["account"] = Value::Null;
    connection["detail"] = Value::Null;
    connection["scopes"] = json!([]);
    connection
}

fn connected(
    descriptor: &Value,
    account_id: Option<&str>,
    probed: Result<&Probe, &TrackerError>,
    credential: &Credential,
) -> Value {
    let mut connection = descriptor.clone();
    if let Some(account_id) = account_id {
        connection["accountId"] = json!(account_id);
    }
    connection["connected"] = json!(true);
    match probed {
        Ok(probe) => {
            connection["account"] = json!(probe.account);
            connection["detail"] = Value::Null;
            if let Some(workspace) = &probe.workspace {
                connection["workspace"] = json!(workspace);
            }
            connection["scopes"] = json!(probe.scopes);
        }
        Err(error) => {
            connection["account"] = Value::Null;
            connection["detail"] = json!(error.detail());
            connection["scopes"] = json!([]);
        }
    }
    connection["fields"] = Value::Object(credential.fields.clone());
    connection
}

fn store(state: &SharedState) -> SecretStore {
    SecretStore::new(state.config.secrets_dir())
}

/// `current`: the tracker's view of the stored credential.
async fn current(state: &SharedState, descriptor: &Value, account_id: Option<&str>) -> Value {
    let tracker = descriptor["tracker"].as_str().unwrap_or_default();
    match store(state).get(&secret_name(tracker, account_id)) {
        Ok(Some(bytes)) => {
            let credential = decode_credential(&bytes);
            let probed = probe(tracker, &credential).await;
            connected(descriptor, account_id, probed.as_ref(), &credential)
        }
        _ => disconnected(descriptor, account_id),
    }
}

pub(crate) type Binding = (String, String, Option<String>, String, String);

async fn saved_accounts(state: &SharedState) -> Vec<(String, String)> {
    state
        .read(|conn| {
            conn.prepare(
                "SELECT tracker, account_id FROM issue_tracker_accounts
                 ORDER BY created_at, account_id",
            )?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .unwrap_or_default()
}

pub(crate) async fn bindings(state: &SharedState, project_id: Option<&str>) -> Vec<Binding> {
    let project_id = project_id.map(str::to_owned);
    state
        .read(move |conn| {
            let mut statement = conn.prepare(
                "SELECT project_id, tracker, account_id, scope, additional_scopes
                 FROM issue_tracker_bindings WHERE ?1 IS NULL OR project_id = ?1",
            )?;
            statement
                .query_map([&project_id], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<Binding>>>()
        })
        .await
        .unwrap_or_default()
}

async fn list(state: &SharedState) -> Value {
    let descriptors = descriptors();
    let trackers =
        futures_util::future::join_all(descriptors.iter().map(|d| current(state, d, None))).await;
    let saved = saved_accounts(state).await;
    let accounts = futures_util::future::join_all(saved.iter().filter_map(|(tracker, account)| {
        let descriptor = descriptors
            .iter()
            .find(|d| d["tracker"] == json!(tracker))?;
        Some(current(state, descriptor, Some(account)))
    }))
    .await;
    let mut plain = Map::new();
    let mut by_account = Map::new();
    for (project_id, tracker, account_id, scope, additional) in bindings(state, None).await {
        let mut binding = json!({"tracker": tracker, "scope": scope});
        let additional: Vec<String> = serde_json::from_str(&additional).unwrap_or_default();
        if !additional.is_empty() {
            binding["additionalScopes"] = json!(additional);
        }
        match account_id {
            Some(account_id) => {
                binding["accountId"] = json!(account_id);
                by_account.insert(project_id, binding);
            }
            None => {
                plain.insert(project_id, binding);
            }
        }
    }
    json!({
        "trackers": trackers,
        "accounts": accounts,
        "bindings": plain,
        "accountBindings": by_account,
    })
}

fn connection_error(tracker: &str, reason: &str, detail: &str) -> Value {
    json!({
        "_tag": "IssueTrackerConnectionError",
        "tracker": tracker,
        "reason": reason,
        "detail": detail,
    })
}

fn unknown_tracker(tracker: &str) -> Value {
    connection_error(
        tracker,
        "unknown-tracker",
        "This server has no such issue tracker.",
    )
}

/// `requireAccount`: an account id must name a saved account of the tracker.
async fn require_account(
    state: &SharedState,
    tracker: &str,
    account_id: Option<&str>,
) -> Result<Option<String>, Value> {
    let Some(account_id) = account_id else {
        return Ok(None);
    };
    if saved_accounts(state)
        .await
        .iter()
        .any(|(t, a)| t == tracker && a == account_id)
    {
        return Ok(Some(account_id.to_owned()));
    }
    Err(connection_error(
        tracker,
        "failed",
        "This account is not saved on the server.",
    ))
}

async fn disconnect(
    state: &SharedState,
    descriptor: &Value,
    tracker: &str,
    account_id: Option<&str>,
) -> Result<Value, Value> {
    store(state)
        .remove(&secret_name(tracker, account_id))
        .map_err(|_| connection_error(tracker, "failed", "The credential could not be removed."))?;
    let tracker_owned = tracker.to_owned();
    let account = account_id.map(str::to_owned);
    state
        .write(move |conn| {
            let tx = conn;
            match &account {
                None => {
                    tx.execute(
                        "DELETE FROM issue_tracker_bindings WHERE tracker = ?1 AND account_id IS NULL",
                        [&tracker_owned],
                    )?;
                }
                Some(account) => {
                    tx.execute(
                        "DELETE FROM issue_tracker_bindings WHERE tracker = ?1 AND account_id = ?2",
                        [&tracker_owned, account],
                    )?;
                    tx.execute(
                        "DELETE FROM issue_tracker_accounts WHERE tracker = ?1 AND account_id = ?2",
                        [&tracker_owned, account],
                    )?;
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| {
            connection_error(
                tracker,
                "failed",
                "The project bindings could not be cleared.",
            )
        })?;
    Ok(disconnected(descriptor, account_id))
}

/// Whether another of the tracker's accounts already holds this exact credential.
async fn held_elsewhere(
    state: &SharedState,
    tracker: &str,
    account_id: Option<&str>,
    encoded: &str,
) -> bool {
    let mut others: Vec<Option<String>> = vec![None];
    others.extend(
        saved_accounts(state)
            .await
            .into_iter()
            .filter(|(t, _)| t == tracker)
            .map(|(_, a)| Some(a)),
    );
    let secrets = store(state);
    others
        .into_iter()
        .filter(|other| other.as_deref() != account_id)
        .any(|other| {
            secrets
                .get(&secret_name(tracker, other.as_deref()))
                .ok()
                .flatten()
                .is_some_and(|stored| String::from_utf8_lossy(&stored) == encoded)
        })
}

async fn connect(state: &SharedState, payload: &Value) -> Result<Value, Value> {
    let tracker = payload["tracker"].as_str().unwrap_or_default();
    let Some(descriptor) = descriptor(tracker) else {
        return Err(unknown_tracker(tracker));
    };
    let add_account = payload["addAccount"] == json!(true);
    let account_input = payload["accountId"].as_str();
    let Some(token) = payload["token"].as_str() else {
        if add_account {
            return Err(connection_error(
                tracker,
                "failed",
                "A new account needs a credential.",
            ));
        }
        let _guard = account_lock().lock().await;
        let existing = require_account(state, tracker, account_input).await?;
        return disconnect(state, &descriptor, tracker, existing.as_deref()).await;
    };
    let wanted = descriptor["credential"]["fields"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let given = payload["fields"].as_object();
    if let Some(missing) = wanted.iter().find(|field| {
        given
            .and_then(|g| g.get(field["key"].as_str().unwrap_or_default()))
            .is_none()
    }) {
        return Err(connection_error(
            tracker,
            "rejected",
            &format!(
                "{} needs its {} too.",
                descriptor["displayName"].as_str().unwrap_or_default(),
                missing["label"].as_str().unwrap_or_default().to_lowercase()
            ),
        ));
    }
    let credential = Credential {
        token: token.to_owned(),
        fields: wanted
            .iter()
            .filter_map(|field| {
                let key = field["key"].as_str()?;
                Some((key.to_owned(), given?.get(key)?.clone()))
            })
            .collect(),
    };
    let probed = probe(tracker, &credential).await.map_err(|error| {
        let mut out = connection_error(
            tracker,
            if error.reason == "unauthenticated" {
                "rejected"
            } else {
                "failed"
            },
            &error.detail(),
        );
        out["cause"] = error.defect();
        out
    })?;
    let _guard = account_lock().lock().await;
    let account_id = if add_account {
        Some(uuid::Uuid::new_v4().to_string())
    } else {
        require_account(state, tracker, account_input).await?
    };
    let encoded = encode_credential(&credential);
    if held_elsewhere(state, tracker, account_id.as_deref(), &encoded).await {
        return Err(connection_error(
            tracker,
            "failed",
            "This credential is already connected as another account.",
        ));
    }
    let secrets = store(state);
    let name = secret_name(tracker, account_id.as_deref());
    secrets
        .set(&name, encoded.as_bytes())
        .map_err(|_| connection_error(tracker, "failed", "The credential could not be stored."))?;
    if add_account && let Some(account) = &account_id {
        let (tracker_owned, account_owned) = (tracker.to_owned(), account.clone());
        let created_at = crate::time::now_iso();
        let added = state
            .write(move |conn| {
                conn.execute(
                    "INSERT INTO issue_tracker_accounts (tracker, account_id, created_at)
                     VALUES (?1, ?2, ?3)",
                    [&tracker_owned, &account_owned, &created_at],
                )
                .map(|_| ())
            })
            .await;
        if added.is_err() {
            let _ = secrets.remove(&name);
            return Err(connection_error(
                tracker,
                "failed",
                "The account could not be saved.",
            ));
        }
    }
    Ok(connected(
        &descriptor,
        account_id.as_deref(),
        Ok(&probed),
        &credential,
    ))
}

async fn bind_project(state: &SharedState, payload: &Value) -> Result<(), Value> {
    let _guard = account_lock().lock().await;
    let project_id = payload["projectId"].as_str().unwrap_or_default().to_owned();
    let binding = payload.get("binding").filter(|b| b.is_object()).cloned();
    match &binding {
        None => {
            let current = bindings(state, Some(&project_id)).await.into_iter().next();
            if let Some((_, _, account, ..)) = current
                && account.as_deref() != payload["accountId"].as_str()
            {
                return Ok(());
            }
        }
        Some(binding) => {
            let tracker = binding["tracker"].as_str().unwrap_or_default();
            if descriptor(tracker).is_none() {
                return Err(unknown_tracker(tracker));
            }
            require_account(state, tracker, binding["accountId"].as_str()).await?;
        }
    }
    let tracker = binding
        .as_ref()
        .and_then(|b| b["tracker"].as_str())
        .unwrap_or("linear")
        .to_owned();
    let updated_at = crate::time::now_iso();
    state
        .write(move |conn| {
            match binding {
                None => {
                    conn.execute(
                        "DELETE FROM issue_tracker_bindings WHERE project_id = ?1",
                        [&project_id],
                    )?;
                }
                Some(binding) => {
                    let additional = serde_json::to_string(
                        &binding["additionalScopes"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default(),
                    )
                    .unwrap_or_else(|_| "[]".into());
                    conn.execute(
                        "INSERT INTO issue_tracker_bindings
                           (project_id, tracker, account_id, scope, additional_scopes, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                         ON CONFLICT (project_id)
                         DO UPDATE SET tracker = excluded.tracker, account_id = excluded.account_id,
                           scope = excluded.scope, additional_scopes = excluded.additional_scopes,
                           updated_at = excluded.updated_at",
                        rusqlite::params![
                            project_id,
                            binding["tracker"].as_str(),
                            binding["accountId"].as_str(),
                            binding["scope"].as_str(),
                            additional,
                            updated_at,
                        ],
                    )?;
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| {
            connection_error(
                &tracker,
                "failed",
                "The project binding could not be saved.",
            )
        })
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = match tag {
        "issueTrackers.list" => READ,
        "issueTrackers.connect" | "issueTrackers.bindProject" => SETTINGS_WRITE,
        _ => return None,
    };
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    Some(match tag {
        "issueTrackers.list" => success(list(state).await),
        "issueTrackers.connect" => match connect(state, payload).await {
            Ok(value) => success(value),
            Err(error) => fail(error),
        },
        _ => match bind_project(state, payload).await {
            Ok(()) => success(Value::Null),
            Err(error) => fail(error),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names_and_credentials_match_node() {
        assert_eq!(secret_name("linear", None), "issue-tracker-bGluZWFy-token");
        assert_eq!(
            secret_name("jira", Some("a1")),
            "issue-tracker-amlyYQ-account-a1-token"
        );
        let mut fields = Map::new();
        fields.insert("site".into(), json!("x.atlassian.net"));
        let credential = Credential {
            token: "t".into(),
            fields,
        };
        let encoded = encode_credential(&credential);
        assert_eq!(
            encoded,
            r#"{"token":"t","fields":{"site":"x.atlassian.net"}}"#
        );
        assert_eq!(decode_credential(encoded.as_bytes()).token, "t");
        assert_eq!(decode_credential(b"plain").token, "plain");
        assert_eq!(
            jira_site_origin("team").as_deref(),
            Some("https://team.atlassian.net")
        );
        assert!(jira_site_origin("http://x.example").is_none());
    }
}
