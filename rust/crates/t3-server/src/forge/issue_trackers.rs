//! `issueTrackers.list` (`IssueTrackerConnections.list`): the standalone trackers this server
//! offers, the saved accounts, and project bindings.

use serde_json::{Map, Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{require, success};

const READ: &str = "orchestration:read";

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

type Binding = (String, String, Option<String>, String, String);

async fn list(state: &SharedState) -> Value {
    let (accounts, bindings) = state
        .read(|conn| {
            let accounts = conn
                .prepare("SELECT tracker, account_id FROM issue_tracker_accounts")?
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let bindings = conn
                .prepare(
                    "SELECT project_id, tracker, account_id, scope, additional_scopes
                     FROM issue_tracker_bindings",
                )?
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<Binding>>>()?;
            Ok((accounts, bindings))
        })
        .await
        .unwrap_or_default();
    let descriptors = descriptors();
    let trackers: Vec<Value> = descriptors.iter().map(|d| disconnected(d, None)).collect();
    let accounts: Vec<Value> = accounts
        .iter()
        .filter_map(|(tracker, account_id)| {
            descriptors
                .iter()
                .find(|d| d["tracker"] == json!(tracker))
                .map(|d| disconnected(d, Some(account_id)))
        })
        .collect();
    let mut plain = Map::new();
    let mut by_account = Map::new();
    for (project_id, tracker, account_id, scope, additional) in bindings {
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

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    _payload: &Value,
) -> Option<Reply> {
    if tag != "issueTrackers.list" {
        return None;
    }
    if let Some(denied) = require(session, &[READ]) {
        return Some(denied);
    }
    Some(success(list(state).await))
}
