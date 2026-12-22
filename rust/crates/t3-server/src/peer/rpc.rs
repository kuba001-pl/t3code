//! The `peerLinks.*` RPCs.

use serde_json::{Value, json};

use super::relay;
use super::requests::{self, Answer};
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

/// `PeerLinkThreadInput`.
fn thread_target(payload: &Value) -> Result<(String, String), Reply> {
    Ok((
        trimmed(payload, "environmentId")?,
        trimmed(payload, "threadId")?,
    ))
}

/// `PeerLinkRequestAnswerInput.answer`.
fn request_answer(answer: Option<&Value>) -> Result<Answer, Reply> {
    let Some(answer) = answer else {
        return Err(die("Missing key\n  at [\"answer\"]"));
    };
    match answer["type"].as_str() {
        Some("decline") => Ok(Answer::Decline),
        Some("use-existing") => Ok(Answer::UseExisting(trimmed(answer, "environmentId")?)),
        Some("link") => {
            let urls: Vec<String> = answer["urls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|url| url.trim().to_owned())
                .filter(|url| !url.is_empty())
                .collect();
            if urls.is_empty() || Some(urls.len()) != answer["urls"].as_array().map(Vec::len) {
                return Err(die(
                    "Expected a non-blank string\n  at [\"answer\"][\"urls\"]",
                ));
            }
            Ok(Answer::Link(LinkInput {
                urls,
                pairing_code: trimmed(answer, "pairingCode")?,
                access: access(answer)?,
                expected_environment_id: optional(answer, "environmentId")?,
                expected_label: optional(answer, "label")?,
            }))
        }
        _ => Err(die(
            "Expected \"link\" | \"use-existing\" | \"decline\"\n  at [\"answer\"][\"type\"]",
        )),
    }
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
        "peerLinks.names"
        | "peerLinks.subscribeThread"
        | "peerLinks.threadHistoryPage"
        | "peerLinks.threadItem" => &["orchestration:read"],
        "peerLinks.link"
        | "peerLinks.unlink"
        | "peerLinks.pairClient"
        | "peerLinks.pairLink"
        | "peerLinks.answerRequest" => &["access:write"],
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
        "peerLinks.answerRequest" => {
            let thread_id = trimmed(payload, "threadId")?;
            let item_id = trimmed(payload, "turnItemId")?;
            let answer = request_answer(payload.get("answer"))?;
            match requests::answer(state, &thread_id, &item_id, &answer).await {
                Ok(()) => success(Value::Null),
                Err(error) => fail(error),
            }
        }
        "peerLinks.subscribeThread" => {
            let (environment_id, thread_id) = thread_target(payload)?;
            let accepts = |key: &str| payload.get(key) == Some(&json!(true));
            relay::subscribe(
                state,
                &environment_id,
                &thread_id,
                accepts("acceptCompactTurnItems"),
                accepts("acceptDedupedBodies"),
            )
            .await
        }
        "peerLinks.threadHistoryPage" => {
            let (environment_id, thread_id) = thread_target(payload)?;
            let cursor = trimmed(payload, "cursor")?;
            relay::history_page(state, &environment_id, &thread_id, &cursor).await
        }
        "peerLinks.threadItem" => {
            let (environment_id, thread_id) = thread_target(payload)?;
            let item_id = trimmed(payload, "itemId")?;
            relay::item(state, &environment_id, &thread_id, &item_id).await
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
