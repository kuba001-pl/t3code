//! OpenRouter's sign-in (OAuth with PKCE), which creates a key for this environment
//! (`OpenRouterSignIn.ts`). The verifier and the key stay here; clients only open a page.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::time::Instant;

use super::cloud::{CloudSpeech, Provider};

const AUTHORIZE_URL: &str = "https://openrouter.ai/auth";
const EXCHANGE_URL: &str = "https://openrouter.ai/api/v1/auth/keys";
/// How long OpenRouter's codes last.
const LIFETIME: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SignInError {
    Expired,
    Rejected,
    Unavailable,
}

impl SignInError {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Rejected => "rejected",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Expired => "This OpenRouter sign-in expired. Sign in again.",
            Self::Rejected => "OpenRouter didn’t accept this sign-in. Sign in again.",
            Self::Unavailable => "Couldn’t reach OpenRouter. Try again.",
        }
    }
}

struct Pending {
    state: String,
    verifier: String,
    started: Instant,
}

#[derive(Default)]
struct Attempts {
    /// Oldest first.
    pending: Vec<Pending>,
    /// How sign-ins ended, as long as somebody may still wait for one.
    outcomes: Vec<(String, &'static str, Instant)>,
}

pub(crate) struct OpenRouterSignIn {
    http: reqwest::Client,
    cloud: Arc<CloudSpeech>,
    attempts: Mutex<Attempts>,
}

fn token<const SIZE: usize>() -> String {
    let mut bytes = [0; SIZE];
    getrandom::fill(&mut bytes).expect("random bytes");
    URL_SAFE_NO_PAD.encode(bytes)
}

impl OpenRouterSignIn {
    pub fn new(cloud: Arc<CloudSpeech>) -> Self {
        Self {
            http: crate::http_client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("http client"),
            cloud,
            attempts: Mutex::default(),
        }
    }

    /// The page to open. OpenRouter returns to the callback, or shows a code without one.
    pub fn start(&self, callback: Option<&str>, label: &str) -> Value {
        let state = token::<32>();
        let verifier = token::<64>();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let mut url = url::Url::parse(AUTHORIZE_URL).expect("a valid URL");
        {
            let mut query = url.query_pairs_mut();
            if let Some(callback) = callback.filter(|callback| !callback.is_empty()) {
                query.append_pair("callback_url", callback);
            }
            query
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256")
                .append_pair("key_label", label)
                .append_pair("state", &state);
        }
        let mut attempts = self.attempts.lock().expect("sign-ins");
        attempts
            .pending
            .retain(|attempt| attempt.started.elapsed() < LIFETIME);
        attempts
            .outcomes
            .retain(|(_, _, ended)| ended.elapsed() < LIFETIME);
        while attempts.pending.len() >= MAX_PENDING {
            attempts.pending.remove(0);
        }
        attempts.pending.push(Pending {
            state: state.clone(),
            verifier,
            started: Instant::now(),
        });
        json!({ "authorizationUrl": url.as_str(), "state": state })
    }

    /// Exchanges the code of a started sign-in for a key and saves it.
    pub async fn finish(&self, state: &str, code: &str) -> Result<(), SignInError> {
        let attempt = {
            let mut attempts = self.attempts.lock().expect("sign-ins");
            let known = attempts
                .pending
                .iter()
                .position(|attempt| attempt.state == state);
            // A state that is replayed or unknown must not change how the real sign-in ended.
            known.map(|at| attempts.pending.remove(at))
        }
        .ok_or(SignInError::Expired)?;
        let result = self.exchange(&attempt, code).await;
        self.attempts.lock().expect("sign-ins").outcomes.push((
            attempt.state,
            result.map_or_else(SignInError::reason, |()| "signed-in"),
            Instant::now(),
        ));
        result
    }

    async fn exchange(&self, attempt: &Pending, code: &str) -> Result<(), SignInError> {
        if attempt.started.elapsed() >= LIFETIME {
            return Err(SignInError::Expired);
        }
        let response = self
            .http
            .post(EXCHANGE_URL)
            .json(&json!({
                "code": code,
                "code_verifier": attempt.verifier,
                "code_challenge_method": "S256",
            }))
            .send()
            .await
            .map_err(|_| SignInError::Unavailable)?;
        match response.status().as_u16() {
            200..=299 => {}
            400 | 403 => return Err(SignInError::Rejected),
            _ => return Err(SignInError::Unavailable),
        }
        let answer: Value = response
            .json()
            .await
            .map_err(|_| SignInError::Unavailable)?;
        let key = answer["key"].as_str().ok_or(SignInError::Unavailable)?;
        self.cloud
            .set_key(Provider::OpenRouter, json!(key))
            .await
            .map_err(|_| SignInError::Unavailable)
    }

    /// Where a sign-in stands, so that a client sees it end even when a key was saved before.
    pub fn status(&self, state: &str) -> &'static str {
        let attempts = self.attempts.lock().expect("sign-ins");
        let pending = attempts
            .pending
            .iter()
            .any(|attempt| attempt.state == state && attempt.started.elapsed() < LIFETIME);
        if pending {
            return "pending";
        }
        attempts
            .outcomes
            .iter()
            .rev()
            .find(|(known, _, ended)| known == state && ended.elapsed() < LIFETIME)
            .map_or("expired", |(_, status, _)| status)
    }
}
