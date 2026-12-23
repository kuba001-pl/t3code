//! `subscribeAuthAccess` (`apps/server/src/ws.ts`): the pairing links, client sessions and
//! trusted T3 Connect devices, then incremental upserts and removals. Changes are found by
//! diffing snapshots whenever auth state changes in this process (pairing, sessions, revocation,
//! sockets connecting or closing), so events keep Node's shapes and revision numbering.

use std::collections::HashMap;
use std::sync::Mutex;

use rusqlite::Connection;
use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::scope_response;
use crate::time;

const INTERNAL_ADMINISTRATIVE_BOOTSTRAP_SUBJECT: &str = "administrative-bootstrap";
const MCP_APPROVAL_SUBJECT_PREFIX: &str = "mcp-approval:";
const ACCESS_WRITE: &str = "access:write";
const PAIRING_CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const BASE64URL: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Live sockets per session (`SessionStore.markConnected`).
#[derive(Default)]
pub struct Connections {
    counts: Mutex<HashMap<String, usize>>,
}

pub struct ConnectionGuard<'a> {
    connections: &'a Connections,
    session_id: String,
    notify: &'a tokio::sync::watch::Sender<u64>,
}

impl Connections {
    pub fn connect<'a>(
        &'a self,
        session_id: &str,
        notify: &'a tokio::sync::watch::Sender<u64>,
    ) -> ConnectionGuard<'a> {
        *self
            .counts
            .lock()
            .expect("connections")
            .entry(session_id.to_owned())
            .or_default() += 1;
        notify.send_modify(|v| *v += 1);
        ConnectionGuard {
            connections: self,
            session_id: session_id.to_owned(),
            notify,
        }
    }

    fn connected(&self) -> Vec<String> {
        self.counts
            .lock()
            .expect("connections")
            .keys()
            .cloned()
            .collect()
    }
}

impl Drop for ConnectionGuard<'_> {
    fn drop(&mut self) {
        let mut counts = self.connections.counts.lock().expect("connections");
        if let Some(count) = counts.get_mut(&self.session_id) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.session_id);
            }
        }
        drop(counts);
        self.notify.send_modify(|v| *v += 1);
    }
}

/// `connectDeviceVerificationCode`.
fn verification_code(thumbprint: &str) -> String {
    let code: String = thumbprint
        .chars()
        .take(8)
        .map(|c| {
            let value = BASE64URL.find(c).unwrap_or(0);
            PAIRING_CODE_ALPHABET[value % PAIRING_CODE_ALPHABET.len()] as char
        })
        .collect();
    let split = code.len().min(4);
    format!("{}-{}", &code[..split], &code[split..])
}

fn scope_fields(object: &mut serde_json::Map<String, Value>, scopes_json: &str) {
    let scopes: Vec<String> = serde_json::from_str(scopes_json).unwrap_or_default();
    let (legacy, permissions) = scope_response(&scopes);
    object.insert("scopes".into(), json!(legacy));
    object.insert("permissions".into(), json!(permissions));
}

pub(crate) fn pairing_links(connection: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT id, scopes, subject, label, created_at, expires_at, requires_connect_approval,
           proof_key_thumbprint, requested_client_json,
           EXISTS (SELECT 1 FROM auth_connect_devices
             WHERE auth_connect_devices.proof_key_thumbprint = auth_pairing_links.proof_key_thumbprint)
         FROM auth_pairing_links
         WHERE revoked_at IS NULL AND consumed_at IS NULL AND expires_at > ?1
         ORDER BY created_at DESC, id DESC",
    )?;
    let rows = statement.query_map([time::now_iso()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, Option<String>>(7)?,
            row.get::<_, Option<String>>(8)?,
            row.get::<_, i64>(9)?,
        ))
    })?;
    let mut links = Vec::new();
    for row in rows {
        let (id, scopes, subject, label, created, expires, approval, thumbprint, client, approved) =
            row?;
        if (approval == 1 && approved == 1)
            || subject == INTERNAL_ADMINISTRATIVE_BOOTSTRAP_SUBJECT
            || subject.starts_with(MCP_APPROVAL_SUBJECT_PREFIX)
        {
            continue;
        }
        let mut link = serde_json::Map::new();
        link.insert("id".into(), json!(id));
        scope_fields(&mut link, &scopes);
        link.insert("subject".into(), json!(subject));
        if let Some(label) = label.filter(|l| !l.is_empty()) {
            link.insert("label".into(), json!(label));
        }
        link.insert("createdAt".into(), json!(created));
        link.insert("expiresAt".into(), json!(expires));
        if approval == 1
            && let Some(thumbprint) = thumbprint.filter(|t| !t.is_empty())
        {
            let mut request = json!({"verificationCode": verification_code(&thumbprint)});
            if let Some(client) = client.and_then(|c| serde_json::from_str::<Value>(&c).ok()) {
                request["client"] = client;
            }
            link.insert("connectDeviceRequest".into(), request);
        }
        links.push(Value::Object(link));
    }
    // Sorted newest first, as `listPairingLinks` re-sorts by creation time.
    links.sort_by(|a, b| b["createdAt"].as_str().cmp(&a["createdAt"].as_str()));
    Ok(links)
}

pub(crate) fn client_sessions(
    connection: &Connection,
    connected: &[String],
    current: &str,
) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT session_id, subject, scopes, method, client_label, client_ip_address,
           client_user_agent, client_device_type, client_os, client_browser, issued_at,
           expires_at, last_connected_at
         FROM auth_sessions
         WHERE revoked_at IS NULL
           AND (expires_at > ?1 OR session_id IN (SELECT value FROM json_each(?2)))
         ORDER BY issued_at DESC, session_id DESC",
    )?;
    let rows = statement.query_map(
        rusqlite::params![time::now_iso(), json!(connected).to_string()],
        |row| {
            let mut client = serde_json::Map::new();
            for (index, key) in [(4, "label"), (5, "ipAddress"), (6, "userAgent")] {
                if let Some(value) = row
                    .get::<_, Option<String>>(index)?
                    .filter(|v| !v.is_empty())
                {
                    client.insert(key.into(), json!(value));
                }
            }
            client.insert("deviceType".into(), json!(row.get::<_, String>(7)?));
            for (index, key) in [(8, "os"), (9, "browser")] {
                if let Some(value) = row
                    .get::<_, Option<String>>(index)?
                    .filter(|v| !v.is_empty())
                {
                    client.insert(key.into(), json!(value));
                }
            }
            let session_id: String = row.get(0)?;
            let mut session = serde_json::Map::new();
            session.insert("sessionId".into(), json!(session_id));
            session.insert("subject".into(), json!(row.get::<_, String>(1)?));
            scope_fields(&mut session, &row.get::<_, String>(2)?);
            session.insert("method".into(), json!(row.get::<_, String>(3)?));
            session.insert("client".into(), Value::Object(client));
            session.insert("issuedAt".into(), json!(row.get::<_, String>(10)?));
            session.insert("expiresAt".into(), json!(row.get::<_, String>(11)?));
            session.insert(
                "lastConnectedAt".into(),
                json!(row.get::<_, Option<String>>(12)?),
            );
            session.insert("connected".into(), json!(connected.contains(&session_id)));
            session.insert("current".into(), json!(session_id == current));
            Ok(Value::Object(session))
        },
    )?;
    let mut sessions = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    // `bySessionPriority`: managers first, then connected, then newest. Stable like toSorted.
    sessions.sort_by(|a, b| {
        let manages = |s: &Value| {
            s["permissions"]
                .as_array()
                .is_some_and(|p| p.contains(&json!(ACCESS_WRITE)))
        };
        let connected = |s: &Value| s["connected"] == json!(true);
        manages(b)
            .cmp(&manages(a))
            .then(connected(b).cmp(&connected(a)))
            .then(b["issuedAt"].as_str().cmp(&a["issuedAt"].as_str()))
    });
    Ok(sessions)
}

pub(crate) fn connect_devices(connection: &Connection) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(
        "SELECT proof_key_thumbprint, client_json, approved_at FROM auth_connect_devices
         ORDER BY approved_at DESC",
    )?;
    let rows = statement.query_map([], |row| {
        let thumbprint: String = row.get(0)?;
        let mut device = json!({
            "proofKeyThumbprint": thumbprint,
            "verificationCode": verification_code(&thumbprint),
        });
        if let Some(client) = row
            .get::<_, Option<String>>(1)?
            .and_then(|c| serde_json::from_str::<Value>(&c).ok())
        {
            device["client"] = client;
        }
        device["approvedAt"] = json!(row.get::<_, String>(2)?);
        Ok(device)
    })?;
    rows.collect()
}

/// `proofKeyThumbprintOf`: the T3 Connect device key a session was issued to.
pub(crate) fn proof_key_of(
    connection: &Connection,
    session_id: &str,
) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension as _;
    connection
        .query_row(
            "SELECT proof_key_thumbprint FROM auth_sessions
             WHERE session_id = ?1 AND proof_key_thumbprint IS NOT NULL",
            [session_id],
            |row| row.get(0),
        )
        .optional()
}

/// `PairingGrantStore.revokeUnspentLinks`: only T3 Connect mints bind a proof key, so bound links
/// are that key's connect credentials.
pub(crate) fn revoke_unspent_links(
    connection: &Connection,
    proof_key: Option<&str>,
    keep: Option<&str>,
    include_unbound: bool,
    now: &str,
) -> rusqlite::Result<usize> {
    connection.execute(
        "UPDATE auth_pairing_links SET revoked_at = ?1
         WHERE revoked_at IS NULL AND consumed_at IS NULL
           AND ((proof_key_thumbprint IS NOT NULL
                 AND (?2 IS NULL OR proof_key_thumbprint = ?2)
                 AND proof_key_thumbprint IS NOT ?3)
             OR (proof_key_thumbprint IS NULL AND ?4 = 1))",
        rusqlite::params![now, proof_key, keep, i64::from(include_unbound)],
    )
}

/// Ends the session `target`. A T3 Connect device would mint itself a new session right away, so its
/// device trust goes with it, unless `current` says it is the caller's own device.
pub(crate) fn revoke_client_session(
    connection: &Connection,
    current: Option<&str>,
    target: &str,
) -> rusqlite::Result<bool> {
    let target_key = proof_key_of(connection, target)?;
    let own_key = match current {
        Some(current) => proof_key_of(connection, current)?,
        None => None,
    };
    if let Some(key) = target_key.filter(|key| own_key.as_ref() != Some(key)) {
        return Ok(revoke_connect_device(connection, &key)?.0);
    }
    Ok(connection.execute(
        "UPDATE auth_sessions SET revoked_at = ?1 WHERE session_id = ?2 AND revoked_at IS NULL",
        [&time::now_iso(), target],
    )? > 0)
}

/// Ends a device's trust, its unspent connect credentials and its sessions: whether it had trust
/// or a session, and whether anything changed at all.
pub(crate) fn revoke_connect_device(
    connection: &Connection,
    key: &str,
) -> rusqlite::Result<(bool, bool)> {
    let now = time::now_iso();
    let links = revoke_unspent_links(connection, Some(key), None, false, &now)?;
    let removed = connection.execute(
        "DELETE FROM auth_connect_devices WHERE proof_key_thumbprint = ?1",
        [key],
    )?;
    let sessions = connection.execute(
        "UPDATE auth_sessions SET revoked_at = ?1
         WHERE proof_key_thumbprint = ?2 AND revoked_at IS NULL",
        [now.as_str(), key],
    )?;
    Ok((removed + sessions > 0, links + removed + sessions > 0))
}

/// Trusts the device key of a live connect request waiting for approval, which ends the request.
pub(crate) fn approve_connect_device(
    connection: &Connection,
    pairing_link_id: &str,
) -> rusqlite::Result<bool> {
    Ok(connection.execute(
        "INSERT INTO auth_connect_devices (proof_key_thumbprint, client_json, approved_at)
         SELECT proof_key_thumbprint, requested_client_json, ?1
         FROM auth_pairing_links
         WHERE id = ?2 AND requires_connect_approval = 1
           AND proof_key_thumbprint IS NOT NULL AND revoked_at IS NULL
           AND consumed_at IS NULL AND expires_at > ?1
         ON CONFLICT (proof_key_thumbprint) DO UPDATE
           SET client_json = COALESCE(excluded.client_json, auth_connect_devices.client_json)",
        [&time::now_iso(), pairing_link_id],
    )? > 0)
}

/// `AuthPairingLinks.revoke`: false for a link already spent, revoked or answered.
pub(crate) fn revoke_pairing_link(connection: &Connection, id: &str) -> rusqlite::Result<bool> {
    Ok(connection.execute(
        "UPDATE auth_pairing_links
         SET revoked_at = ?1, connect_denied = requires_connect_approval
         WHERE id = ?2 AND revoked_at IS NULL AND consumed_at IS NULL
           AND NOT (requires_connect_approval = 1
             AND proof_key_thumbprint IN (SELECT proof_key_thumbprint FROM auth_connect_devices))",
        [&time::now_iso(), id],
    )? > 0)
}

async fn snapshot(state: &SharedState, current: &str) -> Result<Value, String> {
    let connected = state.host.connections.connected();
    let current = current.to_owned();
    state
        .read(move |connection| {
            Ok(json!({
                "pairingLinks": pairing_links(connection)?,
                "clientSessions": client_sessions(connection, &connected, &current)?,
                "connectDevices": connect_devices(connection)?,
            }))
        })
        .await
        .map_err(|error| error.to_string())
}

fn by_key<'a>(list: &'a Value, key: &str) -> Vec<(String, &'a Value)> {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|item| (item[key].as_str().unwrap_or_default().to_owned(), item))
        .collect()
}

/// The stream: a snapshot, then one event per change, numbered from revision 2.
pub async fn subscribe(state: &SharedState, current_session: &str) -> crate::rpc::Reply {
    let mut changes = state.auth.access_changes.subscribe();
    changes.mark_unchanged();
    let first = match snapshot(state, current_session).await {
        Ok(first) => first,
        Err(message) => {
            return crate::workspace::wire::fail(
                json!({"_tag": "AuthAccessStreamError", "message": message}),
            );
        }
    };
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let state = state.clone();
    let current_session = current_session.to_owned();
    tokio::spawn(async move {
        let mut revision = 1;
        let mut last = first.clone();
        if tx
            .send(vec![
                json!({"version": 1, "revision": revision, "type": "snapshot", "payload": first}),
            ])
            .await
            .is_err()
        {
            return;
        }
        loop {
            tokio::select! {
                changed = changes.changed() => if changed.is_err() { return },
                () = tx.closed() => return,
            }
            let Ok(next) = snapshot(&state, &current_session).await else {
                continue;
            };
            let mut events = Vec::new();
            let mut push = |kind: &str, payload: Value| {
                revision += 1;
                events.push(
                    json!({"version": 1, "revision": revision, "type": kind, "payload": payload}),
                );
            };
            if next["connectDevices"] != last["connectDevices"] {
                push("snapshot", next.clone());
            } else {
                for (list, key, upserted, removed) in [
                    (
                        "pairingLinks",
                        "id",
                        "pairingLinkUpserted",
                        "pairingLinkRemoved",
                    ),
                    (
                        "clientSessions",
                        "sessionId",
                        "clientUpserted",
                        "clientRemoved",
                    ),
                ] {
                    let before = by_key(&last[list], key);
                    let after = by_key(&next[list], key);
                    for (id, item) in &after {
                        if before.iter().find(|(b, _)| b == id).map(|(_, v)| *v) != Some(*item) {
                            push(upserted, (*item).clone());
                        }
                    }
                    for (id, _) in &before {
                        if !after.iter().any(|(a, _)| a == id) {
                            push(removed, json!({key: id}));
                        }
                    }
                }
            }
            last = next;
            if !events.is_empty() && tx.send(events).await.is_err() {
                return;
            }
        }
    });
    crate::rpc::Reply::Feed(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_codes_match_the_contract() {
        // "AAAAAAAA" maps index 0 to '2' for every character.
        assert_eq!(verification_code("AAAAAAAAxyz"), "2222-2222");
        assert_eq!(verification_code("BCDEFGHI"), "3456-789A");
    }
}
