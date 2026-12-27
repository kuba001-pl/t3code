//! What GitHub reports about one pull request as it happens (`gitHubPullRequestEvents.ts`): an
//! event subscription and its stream. Event streams are a preview of GitHub's, so only the app
//! sign-in, itself opt-in, uses them; whoever follows one polls beside it.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use reqwest::{Method, Url};
use serde_json::{Value, json};
use tokio::sync::mpsc::Sender;
use tokio::time::{sleep, timeout};

use super::{
    GitHubError, Request, Source, app, credential, http_client, personal_credential, send, wire_url,
};
use crate::SharedState;
use crate::time::now_ms;

/// Readers fetch the pull request on every event, so what a check suite concluded goes unused.
const EVENT_TYPES: [&str; 5] = [
    "com.github.pull_request.review.submitted.v1",
    "com.github.pull_request.head.changed.v1",
    "com.github.pull_request.state.changed.v1",
    "com.github.pull_request.merge_conflict.v1",
    "com.github.pull_request.check_suite.status.changed.v1",
];
const HOST: &str = "github.com";
const API: &str = "https://api.github.com";
/// GitHub sends a sign of life at least every 15 seconds while a stream is idle.
const SILENCE_LIMIT: Duration = Duration::from_secs(45);
/// A connection open this long was healthy, however it ended.
const HEALTHY_AFTER_MS: i64 = 2 * 60_000;
/// GitHub enables event streams per account, so a refusal holds for a while.
const REFUSED_PAUSE_MS: i64 = 60 * 60_000;
/// Another watch that ends may free a place under the limit per account.
const LIMIT_PAUSE_MS: i64 = 10 * 60_000;
const MAX_FAILURES: u32 = 6;
const MAX_BACKOFF_MS: u64 = 60_000;

/// When GitHub is asked again, for all of it or for one pull request.
static PAUSED: Mutex<Option<HashMap<String, i64>>> = Mutex::new(None);

fn is_paused(key: &str) -> bool {
    let paused = PAUSED.lock().unwrap_or_else(PoisonError::into_inner);
    paused
        .as_ref()
        .and_then(|paused| paused.get(key))
        .is_some_and(|until| *until > now_ms())
}

fn pause(key: &str, milliseconds: i64) {
    PAUSED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert_default()
        .insert(key.to_owned(), now_ms() + milliseconds);
}

/// Deleted at GitHub once its stream has closed, also when its reader is stopped.
struct Subscription {
    state: SharedState,
    id: Option<String>,
    events_url: String,
}

impl Subscription {
    async fn close(mut self) {
        if let Some(id) = self.id.take() {
            unsubscribe(&self.state, &id).await;
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let (Some(id), Ok(runtime)) = (self.id.take(), tokio::runtime::Handle::try_current()) {
            let state = self.state.clone();
            runtime.spawn(async move { unsubscribe(&state, &id).await });
        }
    }
}

async fn unsubscribe(state: &SharedState, id: &str) {
    let request = Request {
        host: HOST,
        operation: "unsubscribePullRequestEvents",
        method: Method::DELETE,
        url: format!(
            "{API}/event-subscriptions/{}",
            crate::auth::encode_uri_component(id)
        ),
        body: None,
        interactive: false,
        graphql: false,
        accept: None,
    };
    let _ = send(&crate::forge::settings(state), request).await;
}

async fn subscribe(state: &SharedState, resource_url: &str) -> Option<Subscription> {
    if is_paused(HOST) || is_paused(resource_url) {
        return None;
    }
    let request = Request {
        host: HOST,
        operation: "subscribePullRequestEvents",
        method: Method::POST,
        url: format!("{API}/event-subscriptions"),
        body: Some(json!({"resource_url": resource_url, "event_types": EVENT_TYPES})),
        interactive: false,
        graphql: false,
        accept: None,
    };
    let answer = match send(&crate::forge::settings(state), request).await {
        Ok(answer) => answer.body,
        Err(error) => {
            match error {
                GitHubError::NotFound { .. } => pause(resource_url, REFUSED_PAUSE_MS),
                GitHubError::Response { status: 403, .. } => pause(HOST, REFUSED_PAUSE_MS),
                GitHubError::Response { status: 422, .. } => pause(HOST, LIMIT_PAUSE_MS),
                _ => {}
            }
            return None;
        }
    };
    let id = match &answer["id"] {
        Value::String(id) => id.clone(),
        Value::Number(id) => id.to_string(),
        _ => return None,
    };
    // The stream's request carries the token, so its address must stay on GitHub's API.
    let events_url = answer["events_url"].as_str()?;
    (Url::parse(events_url).ok()?.origin().ascii_serialization() == API).then(|| Subscription {
        state: state.clone(),
        id: Some(id),
        events_url: events_url.to_owned(),
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Ending {
    Reconnect,
    /// The subscription expired or lost access.
    Renew,
    /// The app's token was refused where the user's own may still read.
    Personal,
    Stop,
}

/// The frames of an event stream, as far as this one needs them.
#[derive(Default)]
struct Frames {
    pending: Vec<u8>,
    event: String,
    data: String,
}

impl Frames {
    /// The frames `chunk` completes, each with its event and data.
    fn feed(&mut self, chunk: &[u8]) -> Vec<(String, String)> {
        self.pending.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                let (event, data) = (
                    std::mem::take(&mut self.event),
                    std::mem::take(&mut self.data),
                );
                if !data.is_empty() {
                    frames.push((event, data));
                }
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => value.clone_into(&mut self.event),
                "data" => {
                    if !self.data.is_empty() {
                        self.data.push('\n');
                    }
                    self.data.push_str(value);
                }
                _ => {}
            }
        }
        frames
    }
}

fn ending_of(data: &str) -> Ending {
    let end: Value = serde_json::from_str(data).unwrap_or_default();
    if end["outcome"] == "subscription_ended" {
        Ending::Renew
    } else {
        Ending::Reconnect
    }
}

/// One connection: `changed` is told when it opens, so its reader catches up, and per event.
/// Gives how it ended and how often it told.
async fn listen(
    state: &SharedState,
    events_url: &str,
    personal: bool,
    changed: &Sender<()>,
) -> (Ending, u32) {
    let settings = crate::forge::settings(state);
    let held = if personal {
        personal_credential(&settings, HOST).await
    } else {
        credential(&settings, HOST).await
    };
    let Ok(held) = held else {
        return (Ending::Reconnect, 0);
    };
    let (client, over_socket) = http_client().await;
    let request = client
        .get(wire_url(events_url, *over_socket))
        // A stream lasts; its silence is what ends it.
        .timeout(Duration::from_secs(u64::from(u32::MAX)))
        .header("accept", "text/event-stream")
        .header("x-github-api-version", "2022-11-28")
        .header("user-agent", "t3code")
        .header("authorization", format!("Bearer {}", held.token));
    let Ok(mut response) = request.send().await else {
        return (Ending::Reconnect, 0);
    };
    match response.status().as_u16() {
        200 => {}
        403 | 404 if held.source == Source::App => return (Ending::Personal, 0),
        403 | 404 => return (Ending::Stop, 0),
        _ => return (Ending::Reconnect, 0),
    }
    let _ = changed.try_send(());
    let mut told = 1;
    let mut frames = Frames::default();
    while let Ok(Ok(Some(chunk))) = timeout(SILENCE_LIMIT, response.chunk()).await {
        for (event, data) in frames.feed(&chunk) {
            if event == "github.stream.end" {
                return (ending_of(&data), told);
            }
            told += 1;
            let _ = changed.try_send(());
        }
    }
    (Ending::Reconnect, told)
}

async fn back_off(failures: u32) {
    let longest = MAX_BACKOFF_MS.min(1_000 << failures);
    let jitter = u64::from(uuid::Uuid::new_v4().as_fields().0) % (longest / 2 + 1);
    sleep(Duration::from_millis(longest / 2 + jitter)).await;
}

/// Tells `changed` when a connection opens and once per change GitHub reports. Ends when GitHub
/// refuses, or at once without the app sign-in.
pub async fn follow(state: SharedState, repository: String, number: u64, changed: Sender<()>) {
    let resource_url = format!("https://{HOST}/{repository}/pull/{number}");
    loop {
        if !matches!(app::token(HOST).await, Ok(Some(_))) {
            return;
        }
        let Some(subscription) = subscribe(&state, &resource_url).await else {
            return;
        };
        let (mut personal, mut failures) = (false, 0);
        let renew = loop {
            let opened_at = now_ms();
            let (ending, told) = listen(&state, &subscription.events_url, personal, &changed).await;
            match ending {
                Ending::Stop => break false,
                Ending::Renew => break true,
                Ending::Personal if personal => break false,
                Ending::Personal => personal = true,
                Ending::Reconnect => {
                    // It tells first that it opened; an event or a long life proves it worked.
                    let healthy = told > 1 || now_ms() - opened_at >= HEALTHY_AFTER_MS;
                    failures = if healthy { 0 } else { failures + 1 };
                    if failures > MAX_FAILURES {
                        break false;
                    }
                    back_off(failures).await;
                }
            }
        };
        subscription.close().await;
        if !renew {
            return;
        }
        back_off(0).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_survive_any_split() {
        let text = b": alive\n\nevent: changed\r\ndata: {\"a\":1}\r\n\r\ndata: x\ndata: y\n\nevent: github.stream.end\ndata: {\"outcome\":\"subscription_ended\"}\n\n";
        for size in [1, 3, 200] {
            let mut frames = Frames::default();
            let got: Vec<_> = text
                .chunks(size)
                .flat_map(|chunk| frames.feed(chunk))
                .collect();
            assert_eq!(got.len(), 3);
            assert_eq!(got[0], ("changed".into(), "{\"a\":1}".into()));
            assert_eq!(got[1], (String::new(), "x\ny".into()));
            assert_eq!(ending_of(&got[2].1), Ending::Renew);
        }
        assert_eq!(ending_of("nonsense"), Ending::Reconnect);
    }
}
