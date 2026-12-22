//! `PeerThreadRelay`: relays a linked environment's thread to a client of this environment, over
//! the link this environment already holds. The stream is the linked environment's own thread
//! subscription, passed on item by item; nothing is held here once the client stops listening.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::serve::{HISTORY_ROUTE, ITEM_ROUTE, STREAM_ROUTE};
use super::{LinkError, probe_timeout};
use crate::SharedState;
use crate::mcp::LINK_EXPIRES_AT_HEADER;
use crate::rpc::Reply;
use crate::workspace::wire::{fail, success, tagged_defect};

/// The linked environment sends a heartbeat every 20 seconds, so a stream this quiet has lost
/// its connection without closing it.
const SILENT_STREAM_TIMEOUT: Duration = Duration::from_secs(75);

/// `PeerLinkThreadReadError`.
fn read_error(
    reason: &str,
    label: Option<&str>,
    message: impl Into<String>,
    cause: Option<Value>,
) -> Value {
    let mut error = json!({
        "_tag": "PeerLinkThreadReadError",
        "reason": reason,
        "label": label,
        "message": message.into(),
    });
    if let Some(cause) = cause {
        error["cause"] = cause;
    }
    error
}

fn unreachable(label: &str, cause: Option<Value>) -> Value {
    read_error(
        "unreachable",
        Some(label),
        format!("{label} did not answer."),
        cause,
    )
}

fn link_defect(error: &LinkError) -> Value {
    tagged_defect("PeerLinkError", error.message.clone(), None)
}

fn transport(error: &reqwest::Error) -> Option<Value> {
    Some(tagged_defect("HttpClientError", error.to_string(), None))
}

fn timed_out() -> Option<Value> {
    Some(tagged_defect("TimeoutError", "Operation timed out", None))
}

/// The linked environment's refusal, as the client that asked hears it.
fn from_status(status: u16, code: Option<&str>, label: &str) -> Value {
    match (status, code) {
        (404, Some("thread_not_found")) => read_error(
            "thread_not_found",
            Some(label),
            format!("That thread is no longer on {label}."),
            None,
        ),
        // An address that stopped serving the route, as after a downgrade there.
        (404, _) => read_error(
            "incompatible",
            Some(label),
            format!(
                "{label} runs a T3 Code version that does not share its threads over a link. Update it to read its threads from here."
            ),
            None,
        ),
        (401 | 403, code) => read_error(
            "rejected",
            Some(label),
            if code == Some("linked_environments_off") {
                format!(
                    "{label} has linked environments turned off. If it runs an older T3 Code version, update it or turn them on in its Settings → Labs."
                )
            } else {
                format!(
                    "{label} refused the read. Its link may have been revoked there; link it again."
                )
            },
            None,
        ),
        (status, _) => unreachable(label, Some(json!(format!("HTTP {status}")))),
    }
}

struct Opened {
    label: String,
    response: reqwest::Response,
    /// How long the peer may take over the rest of an answer that is not a stream.
    timeout: Duration,
}

/// Asks the linked environment for `route` of the thread. Dropping the response is what ends a
/// stream the client stopped listening to.
async fn open(
    state: &SharedState,
    environment_id: &str,
    thread_id: &str,
    route: &str,
    params: &[(&str, &str)],
) -> Result<Opened, Value> {
    if let Some(disabled) = crate::host::managed_policy::links_disabled() {
        return Err(read_error("disabled", None, disabled, None));
    }
    let link = super::get(state, environment_id)
        .await
        .map_err(|error| {
            read_error(
                "unreachable",
                None,
                "This environment could not read its links.",
                Some(link_defect(&error)),
            )
        })?
        .ok_or_else(|| {
            read_error(
                "unknown_link",
                None,
                "This environment is no longer linked to the one this thread is on.",
                None,
            )
        })?;
    let label = link.label;
    let peer = super::resolve(state, environment_id)
        .await
        .map_err(|error| {
            let reason = match error.reason {
                "unknown_link" | "expired" | "incompatible" => error.reason,
                _ => "unreachable",
            };
            let cause = link_defect(&error);
            read_error(reason, Some(&label), error.message, Some(cause))
        })?;
    if peer.capabilities["linkThreadStream"] != true {
        return Err(from_status(404, None, &label));
    }
    let timeout = probe_timeout(&peer.url);
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("thread", thread_id)
        .extend_pairs(params)
        .finish();
    let request = super::http()
        .get(format!("{}{route}?{query}", peer.url))
        .bearer_auth(&peer.token)
        .send();
    // Bounds the headers only: an open stream stays quiet for as long as the thread does. A
    // failure is not recorded: listing checks again whether the peer answers.
    let response = tokio::time::timeout(timeout, request)
        .await
        .map_err(|_| unreachable(&label, timed_out()))?
        .map_err(|error| unreachable(&label, transport(&error)))?;
    let status = response.status().as_u16();
    if status != 200 {
        // A refusal whose body never arrives is still the refusal its status names.
        let body = tokio::time::timeout(timeout, response.json::<Value>()).await;
        let code = match &body {
            Ok(Ok(body)) => body["error"].as_str(),
            _ => None,
        };
        let failure = from_status(status, code, &label);
        // A refusal is still an answer: the link reached the peer, except where it was turned
        // away.
        let recorded = (failure["reason"] != "thread_not_found")
            .then(|| failure["message"].as_str().unwrap_or_default().to_owned());
        super::record_outcome(state, environment_id, recorded).await;
        return Err(failure);
    }
    super::record_outcome(state, environment_id, None).await;
    // A peer renews a link each time it is used, and says when it now ends.
    let renewed = response
        .headers()
        .get(LINK_EXPIRES_AT_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(crate::time::parse_iso);
    if let Some(expires_at) = renewed {
        super::record_expiry(state, environment_id, expires_at).await;
    }
    Ok(Opened {
        label,
        response,
        timeout,
    })
}

async fn read_json(opened: Result<Opened, Value>, key: &str) -> Reply {
    let Opened {
        label,
        response,
        timeout,
    } = match opened {
        Ok(opened) => opened,
        Err(error) => return fail(error),
    };
    // A peer that sends headers and then stalls must not leave the read waiting.
    match tokio::time::timeout(timeout, response.json::<Value>()).await {
        Ok(Ok(mut body)) if body.get(key).is_some() => {
            crate::guest::compact::decode_id_table(&mut body, None);
            success(body)
        }
        Ok(Ok(_)) => fail(unreachable(
            &label,
            Some(tagged_defect(
                "SchemaError",
                format!("Missing key\n  at [\"{key}\"]"),
                None,
            )),
        )),
        Ok(Err(error)) => fail(unreachable(&label, transport(&error))),
        Err(_) => fail(unreachable(&label, timed_out())),
    }
}

/// `peerLinks.threadHistoryPage`: the turns before a snapshot's window.
pub async fn history_page(
    state: &SharedState,
    environment_id: &str,
    thread_id: &str,
    cursor: &str,
) -> Reply {
    let params = [("cursor", cursor), ("compactIds", "1")];
    let opened = open(state, environment_id, thread_id, HISTORY_ROUTE, &params).await;
    read_json(opened, "items").await
}

/// `peerLinks.threadItem`: one item in full, for a row the reader opens.
pub async fn item(
    state: &SharedState,
    environment_id: &str,
    thread_id: &str,
    item_id: &str,
) -> Reply {
    let params = [("item", item_id)];
    let opened = open(state, environment_id, thread_id, ITEM_ROUTE, &params).await;
    read_json(opened, "item").await
}

/// One server-sent event's item. One this version cannot read is skipped, as the owner's own
/// client skips it.
fn stream_item(event: &str) -> Option<Value> {
    let data: Vec<&str> = event
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|data| data.strip_prefix(' ').unwrap_or(data))
        .collect();
    let mut item: Value = serde_json::from_str(&data.join("\n")).ok()?;
    match item["kind"].as_str() {
        Some("snapshot") => crate::guest::compact::decode_id_table(&mut item, Some("projection")),
        Some("event" | "synchronized") => {}
        _ => return None,
    }
    Some(item)
}

/// `peerLinks.subscribeThread`: a snapshot of the thread, then its live items, until the client
/// or the peer ends it.
pub async fn subscribe(
    state: &SharedState,
    environment_id: &str,
    thread_id: &str,
    compact_turn_items: bool,
    dedupe_bodies: bool,
) -> Reply {
    let mut params = Vec::new();
    if compact_turn_items {
        params.push(("compactTurnItems", "1"));
    }
    if dedupe_bodies {
        params.push(("dedupeBodies", "1"));
    }
    params.push(("compactIds", "1"));
    let opened = open(state, environment_id, thread_id, STREAM_ROUTE, &params).await;
    let Opened {
        label,
        mut response,
        ..
    } = match opened {
        Ok(opened) => opened,
        Err(error) => return fail(error),
    };
    let (tx, rx) = mpsc::channel::<Vec<Value>>(16);
    let (ended, exit) = oneshot::channel();
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::new();
        let failure = loop {
            let chunk = tokio::select! {
                chunk = tokio::time::timeout(SILENT_STREAM_TIMEOUT, response.chunk()) => chunk,
                () = tx.closed() => return,
            };
            match chunk {
                Ok(Ok(Some(bytes))) => {
                    // Only what is new can complete an event, or the byte before it.
                    let mut from = buffer.len().saturating_sub(1);
                    buffer.extend_from_slice(&bytes);
                    let mut items = Vec::new();
                    let mut start = 0;
                    while let Some(at) = buffer[from..].windows(2).position(|pair| pair == b"\n\n")
                    {
                        let end = from + at;
                        items.extend(stream_item(&String::from_utf8_lossy(&buffer[start..end])));
                        start = end + 2;
                        from = start;
                    }
                    buffer.drain(..start);
                    if !items.is_empty() && tx.send(items).await.is_err() {
                        return;
                    }
                }
                Ok(Err(error)) => break unreachable(&label, transport(&error)),
                // The peer closed the stream: the client hears it and asks again.
                Ok(Ok(None)) | Err(_) => break unreachable(&label, None),
            }
        };
        let _ = ended.send(match fail(failure) {
            Reply::Exit(exit) => exit,
            _ => unreachable!("fail answers with an exit"),
        });
    });
    Reply::FeedThenExit(rx, exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeats_and_unknown_items_are_skipped() {
        assert_eq!(stream_item(": ping"), None);
        assert_eq!(stream_item("data: {\"kind\":\"later\"}"), None);
        assert_eq!(
            stream_item("data: {\"kind\":\"synchronized\"}"),
            Some(json!({"kind": "synchronized"}))
        );
    }
}
