//! `subscribeDiscoveredLocalServers` (`apps/server/src/ws.ts`, `preview/PortScanner.ts`): an
//! initial scan for this caller, then one list per change from the shared, retained poll.

mod parse;
mod scanner;

use std::sync::{Arc, OnceLock};

use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, require};

use parse::{CONFIGURED_LOCAL_SERVER_URLS_MAX_ITEMS, PREVIEW_URL_MAX_LENGTH, Server};

const READ: &str = "orchestration:read";

pub(crate) use scanner::has_agent_server_for_threads;

static SCANNER: OnceLock<Arc<scanner::Scanner>> = OnceLock::new();

fn scanner() -> Arc<scanner::Scanner> {
    SCANNER
        .get_or_init(|| Arc::new(scanner::Scanner::new()))
        .clone()
}

/// Handles `subscribeDiscoveredLocalServers`.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    if tag != "subscribeDiscoveredLocalServers" {
        return None;
    }
    if let Some(denied) = require(session, &[READ]) {
        return Some(denied);
    }
    Some(match decode_configured_urls(payload) {
        Ok(configured_urls) => subscribe(state, configured_urls),
        Err(defect) => die(defect),
    })
}

/// The payload schema: `{configuredUrls?: ConfiguredLocalServerUrls}`, items trimmed.
fn decode_configured_urls(payload: &Value) -> Result<Vec<String>, String> {
    let Some(object) = payload.as_object() else {
        return Err("Expected object".into());
    };
    let at = "\n  at [\"configuredUrls\"]";
    let items = match object.get("configuredUrls") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(format!("Expected array | null{at}")),
    };
    let mut urls = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let issue = |message: &str| format!("{message}{at}[{index}]");
        let Some(text) = item.as_str() else {
            return Err(issue("Expected string"));
        };
        let trimmed = parse::js_trim(text);
        if trimmed.is_empty() {
            return Err(issue("Expected a non-blank string"));
        }
        if parse::utf16_len(trimmed) > PREVIEW_URL_MAX_LENGTH {
            return Err(issue(&format!(
                "Expected a value with a length of at most {PREVIEW_URL_MAX_LENGTH}"
            )));
        }
        urls.push(trimmed.to_owned());
    }
    if urls.len() > CONFIGURED_LOCAL_SERVER_URLS_MAX_ITEMS {
        return Err(format!(
            "Expected a value with a length of at most {CONFIGURED_LOCAL_SERVER_URLS_MAX_ITEMS}{at}"
        ));
    }
    Ok(urls)
}

fn server_list(servers: &[Server]) -> Value {
    json!({
        "servers": servers.iter().map(Server::to_json).collect::<Vec<_>>(),
        "scannedAt": crate::time::now_iso(),
        "configuredUrlProbing": true,
    })
}

fn subscribe(state: &SharedState, configured_urls: Vec<String>) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let scanner = scanner();
    let foreground: Arc<dyn Fn() -> bool + Send + Sync> = {
        let state = state.clone();
        Arc::new(move || should_run_opportunistic_work(&state))
    };
    tokio::spawn(async move {
        scanner.retain(foreground).await;
        let initial = scanner.scan(&configured_urls).await;
        let (notify, mut changes) = tokio::sync::mpsc::unbounded_channel();
        let listener = scanner.subscribe(&configured_urls, initial.clone(), notify);
        if tx.send(vec![server_list(&initial)]).await.is_ok() {
            loop {
                tokio::select! {
                    Some(servers) = changes.recv() => {
                        if tx.send(vec![server_list(&servers)]).await.is_err() {
                            break;
                        }
                    }
                    () = tx.closed() => break,
                }
            }
        }
        scanner.unsubscribe(listener);
        scanner.release().await;
    });
    Reply::Feed(rx)
}

/// `BackgroundPolicy.shouldRunOpportunisticWork`.
fn should_run_opportunistic_work(state: &SharedState) -> bool {
    crate::host::background::get().should_run_opportunistic_work(&state.host.settings.get())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    #[test]
    fn decodes_configured_urls_with_schema_messages() {
        assert_eq!(decode_configured_urls(&json!({})), Ok(vec![]));
        assert_eq!(
            decode_configured_urls(&json!({"configuredUrls": null})),
            Ok(vec![])
        );
        assert_eq!(
            decode_configured_urls(&json!({"configuredUrls": [" http://localhost:3000 "]})),
            Ok(vec!["http://localhost:3000".to_owned()])
        );
        assert_eq!(
            decode_configured_urls(&json!("x")),
            Err("Expected object".to_owned())
        );
        assert_eq!(
            decode_configured_urls(&json!({"configuredUrls": "x"})),
            Err("Expected array | null\n  at [\"configuredUrls\"]".to_owned())
        );
        assert_eq!(
            decode_configured_urls(&json!({"configuredUrls": ["a", 5]})),
            Err("Expected string\n  at [\"configuredUrls\"][1]".to_owned())
        );
        assert_eq!(
            decode_configured_urls(&json!({"configuredUrls": ["  "]})),
            Err("Expected a non-blank string\n  at [\"configuredUrls\"][0]".to_owned())
        );
        let many: Vec<&str> = vec!["a"; 33];
        assert_eq!(
            decode_configured_urls(&json!({"configuredUrls": many})),
            Err(
                "Expected a value with a length of at most 32\n  at [\"configuredUrls\"]"
                    .to_owned()
            )
        );
    }

    #[test]
    fn resolves_client_low_power_pause_from_profiles() {
        let settings = |value: Value| value.as_object().cloned().unwrap();
        let pause_when_client_low_power = |settings: &Map<String, Value>| {
            crate::host::settings_patch::background_lease_policy(settings).1
        };
        assert!(pause_when_client_low_power(&Map::new()));
        assert!(!pause_when_client_low_power(&settings(json!({
            "backgroundActivity": {"profile": "performance", "overrides": {}}
        }))));
        assert!(!pause_when_client_low_power(&settings(json!({
            "backgroundActivity": {"profile": "custom", "overrides": {"pauseWhenClientLowPower": false}}
        }))));
        assert!(!pause_when_client_low_power(&settings(json!({
            "backgroundActivity": {"profile": "balanced", "overrides": {}},
            "backgroundActivityProfile": "performance"
        }))));
    }
}
