//! The `peerLinks.*` RPCs.

use serde_json::{Value, json};

use super::{LinkError, LinkInput};
use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, fail, non_blank, require, success};

pub(super) const ACCESS_LEVELS: [&str; 5] = [
    "read-only",
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];

fn trimmed(payload: &Value, key: &str) -> Result<String, Reply> {
    non_blank(payload, key).map(|text| text.trim().to_owned())
}

/// `Schema.optionalKey(TrimmedNonEmptyString)`.
fn optional(payload: &Value, key: &str) -> Result<Option<String>, Reply> {
    if payload.get(key).is_none() {
        return Ok(None);
    }
    trimmed(payload, key).map(Some)
}

fn access(payload: &Value) -> Result<String, Reply> {
    match payload.get("access") {
        None => Err(die("Missing key\n  at [\"access\"]")),
        Some(level) => match level.as_str().filter(|level| ACCESS_LEVELS.contains(level)) {
            Some(level) => Ok(level.to_owned()),
            None => Err(die(format!(
                "Expected {}\n  at [\"access\"]",
                ACCESS_LEVELS
                    .map(|level| format!("\"{level}\""))
                    .join(" | ")
            ))),
        },
    }
}

fn link_input(payload: &Value) -> Result<LinkInput, Reply> {
    let mut urls = vec![trimmed(payload, "url")?];
    if let Some(more) = payload.get("alternateUrls") {
        let Some(more) = more.as_array() else {
            return Err(die("Expected array\n  at [\"alternateUrls\"]"));
        };
        for (index, url) in more.iter().enumerate() {
            match url.as_str().map(str::trim) {
                Some(url) if !url.is_empty() => urls.push(url.to_owned()),
                Some(_) => {
                    return Err(die(format!(
                        "Expected a non-blank string\n  at [\"alternateUrls\"][{index}]"
                    )));
                }
                None => {
                    return Err(die(format!(
                        "Expected string\n  at [\"alternateUrls\"][{index}]"
                    )));
                }
            }
        }
    }
    Ok(LinkInput {
        urls,
        pairing_code: trimmed(payload, "pairingCode")?,
        access: access(payload)?,
        expected_environment_id: optional(payload, "expectedEnvironmentId")?,
        expected_label: optional(payload, "expectedLabel")?,
    })
}

fn answer(result: Result<Value, LinkError>) -> Reply {
    match result {
        Ok(value) => success(value),
        Err(error) => fail(error.to_json()),
    }
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scopes: &[&str] = match tag {
        "peerLinks.list" => &["access:read"],
        "peerLinks.names" => &["orchestration:read"],
        "peerLinks.link" | "peerLinks.unlink" | "peerLinks.pairClient" | "peerLinks.pairLink" => {
            &["access:write"]
        }
        _ => return None,
    };
    if let Some(denied) = require(session, scopes) {
        return Some(denied);
    }
    Some(match handle(state, session, tag, payload).await {
        Ok(reply) | Err(reply) => reply,
    })
}

async fn handle(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Result<Reply, Reply> {
    Ok(match tag {
        "peerLinks.list" => answer(
            super::list(state)
                .await
                .map(|links| json!({"links": links})),
        ),
        "peerLinks.names" => answer(super::names(state).await.map(|names| {
            let links: Vec<Value> = names
                .into_iter()
                .map(|(id, label)| json!({"environmentId": id, "label": label}))
                .collect();
            json!({"links": links})
        })),
        "peerLinks.link" => {
            let input = link_input(payload)?;
            answer(
                super::link(state, &input, false)
                    .await
                    .map(|(link, _)| link.to_json()),
            )
        }
        "peerLinks.unlink" => {
            let id = trimmed(payload, "environmentId")?;
            answer(
                super::unlink(state, &id)
                    .await
                    .map(|(removed, ended)| json!({"removed": removed, "endedThere": ended})),
            )
        }
        "peerLinks.pairClient" => {
            let id = trimmed(payload, "environmentId")?;
            answer(super::pairing::request(state, session, &id, None).await)
        }
        _ => {
            let id = trimmed(payload, "environmentId")?;
            let access = access(payload)?;
            // A code never hands out access its caller does not hold.
            let granted = crate::mcp_oauth::mcp_client_scopes(&access);
            if let Some(denied) = require(session, &granted) {
                return Err(denied);
            }
            answer(super::pairing::request(state, session, &id, Some(&access)).await)
        }
    })
}
