//! `t3 auth`: pairing links, sessions and T3 Connect devices (`cli/auth.ts`, `cliAuthFormat.ts`).

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::auth::{ClientMetadata, NewSession, SessionMethod};
use crate::host::access;
use crate::time::format_iso;

use super::home::{self, Home};
use super::parser::Args;
use super::running_server::{ServerClient, change_state};
use super::{Failure, Outcome};

const ACCESS_WRITE: &str = "access:write";

/// `--scope`, each once, or the scopes a paired client gets.
pub fn scopes(args: &Args) -> Vec<String> {
    let mut scopes: Vec<String> = Vec::new();
    for scope in args.all("scope") {
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    if scopes.is_empty() {
        scopes = crate::auth::standard_scopes();
    }
    scopes
}

/// Prints `JSON.stringify(value, null, 2)` and a blank line.
fn print_json(value: &Value) {
    println!("{value:#}\n");
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|text| !text.is_empty())
}

/// `formatClientMetadata`.
fn describe_client(client: &Value) -> String {
    let details: Vec<&str> = [
        text(client, "label"),
        text(client, "deviceType").filter(|kind| *kind != "unknown"),
        text(client, "os"),
        text(client, "browser"),
        text(client, "ipAddress"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if details.is_empty() {
        "unlabeled client".to_owned()
    } else {
        details.join(" | ")
    }
}

fn joined(list: &Value) -> String {
    let words: Vec<&str> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    words.join(" ")
}

/// The named fields of `value`, where it has them.
fn pick(value: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|key| Some(((*key).to_owned(), value.get(key)?.clone())))
        .collect()
}

pub async fn run(path: &[&str], args: &Args) -> Outcome {
    if path.len() < 2 {
        return Err(Failure::Help(Vec::new()));
    }
    let home = Home::open(home::config(args)?)?;
    match path {
        ["pairing", "create"] => create_link(&home, args),
        ["pairing", "list"] => list_links(&home, args),
        ["pairing", "revoke"] => {
            let id = args.text("id").unwrap_or_default();
            let revoked = change(
                &home,
                (
                    "/api/auth/pairing-links/revoke",
                    json!({ "id": id }),
                    "revoked",
                ),
                |connection| access::revoke_pairing_link(connection, id),
            )
            .await?;
            println!(
                "{}\n",
                if revoked {
                    format!("Revoked pairing credential {id}.")
                } else {
                    format!("No active pairing credential found for {id}.")
                }
            );
            Ok(())
        }
        ["session", "issue"] => issue_session(&home, args),
        ["session", "list"] => list_sessions(&home, args),
        ["session", "revoke"] => {
            let id = args.text("session-id").unwrap_or_default();
            let revoked = change(
                &home,
                (
                    "/api/auth/clients/revoke",
                    json!({ "sessionId": id }),
                    "revoked",
                ),
                |connection| access::revoke_client_session(connection, None, id),
            )
            .await?;
            println!(
                "{}\n",
                if revoked {
                    format!("Revoked session {id}.")
                } else {
                    format!("No active session found for {id}.")
                }
            );
            Ok(())
        }
        ["connect-device", "list"] => list_devices(&home, args),
        ["connect-device", "approve"] => approve_device(&home, args).await,
        ["connect-device", "revoke"] => revoke_device(&home, args).await,
        _ => Err(Failure::Help(Vec::new())),
    }
}

/// Posts `(path, payload)` to the running server and reads `field` of its answer, or makes the
/// change here.
async fn change(
    home: &Home,
    (path, payload, field): (&str, Value, &str),
    locally: impl FnOnce(&Connection) -> rusqlite::Result<bool>,
) -> Result<bool, Failure> {
    let via_server = async |client: &ServerClient<'_>| {
        let answer = client
            .send(reqwest::Method::POST, path, Some(&payload))
            .await?;
        Ok(answer[field] == true)
    };
    change_state(home, &[ACCESS_WRITE], via_server, async || {
        Ok(home.db.write(locally)?)
    })
    .await
}

fn create_link(home: &Home, args: &Args) -> Outcome {
    let scopes = scopes(args);
    let label = args.text("label");
    let ttl = args.int("ttl").unwrap_or(crate::auth::PAIRING_TTL_MS);
    if let Some(refusal) = crate::host::managed_policy::pairing_refusal() {
        return Err(Failure::error("ManagedPolicyRefusedError", refusal));
    }
    let link = home.db.write(|connection| {
        crate::auth::create_pairing_link(connection, &scopes, "one-time-token", label, ttl)
    })?;
    let expires = format_iso(link.expires_at_ms);
    let url = args.text("base-url").map(|base| {
        let plain = base.split(['?', '#']).next().unwrap_or(base);
        crate::auth::pairing_url(plain, &link.credential)
    });
    if args.flag("json") {
        let mut shown = Map::new();
        shown.insert("id".into(), json!(link.id));
        shown.insert("credential".into(), json!(link.credential));
        if let Some(label) = label.filter(|label| !label.is_empty()) {
            shown.insert("label".into(), json!(label));
        }
        shown.insert("scopes".into(), json!(scopes));
        shown.insert("expiresAt".into(), json!(expires));
        if let Some(url) = url {
            shown.insert("pairUrl".into(), json!(url));
        }
        print_json(&Value::Object(shown));
        return Ok(());
    }
    println!("Issued client pairing token {}.", link.id);
    println!("Token: {}", link.credential);
    if let Some(url) = url {
        println!("Pair URL: {url}");
    }
    println!("Expires at: {expires}\n");
    Ok(())
}

fn list_links(home: &Home, args: &Args) -> Outcome {
    let links = home.db.read(access::pairing_links)?;
    if args.flag("json") {
        let shown: Vec<Value> = links
            .iter()
            .map(|link| {
                let mut shown = pick(link, &["id", "label"]);
                shown.insert("scopes".into(), link["permissions"].clone());
                shown.extend(pick(link, &["createdAt", "expiresAt"]));
                Value::Object(shown)
            })
            .collect();
        print_json(&Value::from(shown));
        return Ok(());
    }
    if links.is_empty() {
        println!("No active pairing credentials.\n");
        return Ok(());
    }
    let blocks: Vec<String> = links
        .iter()
        .map(|link| {
            let field = |key: &str| link[key].as_str().unwrap_or_default();
            let label = text(link, "label").map_or(String::new(), |label| format!(" ({label})"));
            format!(
                "{}{label}\n  scopes: {}\n  created: {}\n  expires: {}",
                field("id"),
                joined(&link["permissions"]),
                field("createdAt"),
                field("expiresAt"),
            )
        })
        .collect();
    println!("{}\n", blocks.join("\n\n"));
    Ok(())
}

fn issue_session(home: &Home, args: &Args) -> Outcome {
    let scopes = scopes(args);
    let subject = args.text("subject").unwrap_or("cli-issued-session");
    let label = args.owned("label").filter(|label| !label.is_empty());
    let session = home.db.write(|connection| {
        home.auth.issue(
            connection,
            &NewSession {
                subject,
                scopes: &scopes,
                method: SessionMethod::Bearer,
                client: &ClientMetadata {
                    label: label.clone(),
                    device_type: Some("bot".into()),
                    ..ClientMetadata::default()
                },
                runtime_mode_ceiling: None,
                peer_link: false,
                proof_key: None,
                ttl_ms: args.int("ttl"),
            },
        )
    })?;
    if args.flag("token-only") {
        println!("{}\n", session.token);
        return Ok(());
    }
    let mut client = Map::new();
    if let Some(label) = label {
        client.insert("label".into(), json!(label));
    }
    client.insert("deviceType".into(), json!("bot"));
    let client = Value::Object(client);
    let expires = format_iso(session.expires_at_ms);
    if args.flag("json") {
        print_json(&json!({
            "sessionId": session.session_id,
            "token": session.token,
            "method": SessionMethod::Bearer.as_str(),
            "scopes": scopes,
            "subject": subject,
            "client": client,
            "expiresAt": expires,
        }));
        return Ok(());
    }
    println!("Issued bearer access token {}.", session.session_id);
    println!("Scopes: {}", scopes.join(" "));
    println!("Token: {}", session.token);
    println!("Subject: {subject}");
    println!("Client: {}", describe_client(&client));
    println!("Expires at: {expires}\n");
    Ok(())
}

fn list_sessions(home: &Home, args: &Args) -> Outcome {
    let sessions = home
        .db
        .read(|connection| access::client_sessions(connection, &[], ""))?;
    if args.flag("json") {
        const SHOWN: [&str; 9] = [
            "sessionId",
            "method",
            "scopes",
            "subject",
            "client",
            "connected",
            "issuedAt",
            "expiresAt",
            "lastConnectedAt",
        ];
        let shown = sessions.iter().map(|session| {
            let mut shown = pick(session, &SHOWN);
            // What the wire calls scopes is the part old clients know.
            shown.insert("scopes".into(), session["permissions"].clone());
            Value::Object(shown)
        });
        print_json(&shown.collect());
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No active sessions.\n");
        return Ok(());
    }
    let blocks: Vec<String> = sessions
        .iter()
        .map(|session| {
            let field = |key: &str| session[key].as_str().unwrap_or_default();
            format!(
                "{}\n  scopes: {}\n  method: {}\n  subject: {}\n  client: {}\n  issued: {}\n  \
                 last connected: {}\n  expires: {}",
                field("sessionId"),
                joined(&session["permissions"]),
                field("method"),
                field("subject"),
                describe_client(&session["client"]),
                field("issuedAt"),
                text(session, "lastConnectedAt").unwrap_or("never"),
                field("expiresAt"),
            )
        })
        .collect();
    println!("{}\n", blocks.join("\n\n"));
    Ok(())
}

fn list_devices(home: &Home, args: &Args) -> Outcome {
    let (links, trusted) = home.db.read(|connection| {
        Ok((
            access::pairing_links(connection)?,
            access::connect_devices(connection)?,
        ))
    })?;
    let waiting: Vec<Value> = links
        .iter()
        .filter_map(|link| link.get("connectDeviceRequest").cloned())
        .collect();
    if args.flag("json") {
        print_json(&json!({ "waiting": waiting, "trusted": trusted }));
        return Ok(());
    }
    let code = |device: &Value| {
        device["verificationCode"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    println!(
        "{}",
        if waiting.is_empty() {
            "No devices are waiting for approval."
        } else {
            "Waiting for approval:"
        }
    );
    for request in &waiting {
        println!(
            "  {}  {}",
            code(request),
            describe_client(&request["client"])
        );
    }
    println!();
    println!(
        "{}",
        if trusted.is_empty() {
            "No trusted T3 Connect devices."
        } else {
            "Trusted:"
        }
    );
    for device in &trusted {
        println!(
            "  {}  {}  since {}",
            code(device),
            describe_client(&device["client"]),
            device["approvedAt"].as_str().unwrap_or_default()
        );
    }
    println!();
    Ok(())
}

/// `normalizeVerificationCode`: a typed code without its dash, spaces and case.
fn plain_code(code: &str) -> String {
    code.to_uppercase()
        .chars()
        .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        .collect()
}

fn shows(device: &Value, wanted: &str) -> bool {
    device["verificationCode"]
        .as_str()
        .is_some_and(|code| plain_code(code) == plain_code(wanted))
}

async fn approve_device(home: &Home, args: &Args) -> Outcome {
    let code = args.text("code").unwrap_or_default();
    let links = home.db.read(access::pairing_links)?;
    let matching: Vec<&str> = links
        .iter()
        .filter(|link| shows(&link["connectDeviceRequest"], code))
        .filter_map(|link| link["id"].as_str())
        .collect();
    let approved = match matching[..] {
        [id] => {
            change(
                home,
                (
                    "/api/auth/connect-devices/approve",
                    json!({ "pairingLinkId": id }),
                    "approved",
                ),
                |connection| access::approve_connect_device(connection, id),
            )
            .await?
        }
        _ => false,
    };
    println!(
        "{}\n",
        if approved {
            format!("Approved {code}. The device connects on its next try.")
        } else {
            format!("No device waiting for approval shows {code}.")
        }
    );
    Ok(())
}

async fn revoke_device(home: &Home, args: &Args) -> Outcome {
    let code = args.text("code").unwrap_or_default();
    let devices = home.db.read(access::connect_devices)?;
    let matching: Vec<&str> = devices
        .iter()
        .filter(|device| shows(device, code))
        .filter_map(|device| device["proofKeyThumbprint"].as_str())
        .collect();
    match matching[..] {
        [] => println!("No trusted device shows {code}.\n"),
        [key] => {
            change(
                home,
                (
                    "/api/auth/connect-devices/revoke",
                    json!({ "proofKeyThumbprint": key }),
                    "revoked",
                ),
                |connection| Ok(access::revoke_connect_device(connection, key)?.0),
            )
            .await?;
            println!(
                "Revoked {code}. If approval for new devices is off, it can connect again on its \
                 own.\n"
            );
        }
        _ => println!("More than one trusted device shows {code}; revoke it from a client.\n"),
    }
    Ok(())
}
