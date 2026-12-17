//! `sourceControl.signIn*`, `appAccess`, `starred` and `star` (`SourceControlSignIn.ts`).
//!
//! Only GitHub's driver signs in or stars, and its app sign-in is on only with the
//! `github_app_client_id` feature flag, which this server treats as unset (see
//! `host/source_control_discovery.rs`): every sign-in is refused and access reads `signed-out`.

use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::forge::github::{self, Request};
use crate::rpc::Reply;
use crate::workspace::wire::{fail, require, success};

const READ: &str = "orchestration:read";
const SETTINGS_WRITE: &str = "settings:write";
const SOURCE_CONTROL_WRITE: &str = "source-control:write";
/// `APP_SIGN_IN.appName`.
const APP_NAME: &str = "T3 Code for GitHub";

fn sign_in_error(provider: &str, host: &str, reason: &str, detail: String) -> Value {
    json!({
        "_tag": "SourceControlSignInError",
        "provider": provider,
        "host": host,
        "reason": reason,
        "detail": detail,
    })
}

/// `signInFor` and the GitHub app sign-in with no client ID.
fn sign_in(tag: &str, provider: &str, raw_host: &str) -> Result<Value, Value> {
    if provider != "github" {
        return Err(sign_in_error(
            provider,
            raw_host,
            "unsupported",
            format!("This server cannot sign in to {provider}. Use a token or the host's CLI."),
        ));
    }
    let host = raw_host.trim().to_lowercase();
    match tag {
        "sourceControl.signInStart" => Err(sign_in_error(
            provider,
            &host,
            "unsupported",
            format!("This server is not set up to sign in with {APP_NAME}."),
        )),
        // Nothing can have started, so nothing is pending.
        "sourceControl.signInWait" => Err(sign_in_error(
            provider,
            &host,
            "not-started",
            "No sign-in is in progress. Start again.".into(),
        )),
        _ => Ok(Value::Null),
    }
}

/// `starredPath`: `owner/name` only; "." and ".." would normalize out of `user/starred`.
fn starred_path(repository: &str) -> Option<String> {
    let segments: Vec<&str> = repository.split('/').collect();
    (segments.len() == 2 && segments.iter().all(|s| !["", ".", ".."].contains(s))).then(|| {
        let encoded: Vec<String> = segments
            .iter()
            .map(|s| crate::forge::remote::encode_uri_component(s))
            .collect();
        format!("user/starred/{}", encoded.join("/"))
    })
}

/// `isRepositoryStarred` / `starRepository`: only 204 means starred; any failure reads as false.
async fn star_request(state: &SharedState, host: &str, repository: &str, star: bool) -> bool {
    let Some(path) = starred_path(repository) else {
        return false;
    };
    let (base, _) = github::api_urls(host);
    let settings = crate::forge::settings(state);
    let answer = github::send(
        &settings,
        Request {
            host,
            operation: if star {
                "starRepository"
            } else {
                "isRepositoryStarred"
            },
            method: if star {
                reqwest::Method::PUT
            } else {
                reqwest::Method::GET
            },
            url: format!("{base}/{path}"),
            body: None,
            interactive: false,
            graphql: false,
            accept: None,
        },
    )
    .await;
    answer.is_ok_and(|answer| answer.status == 204)
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let (scope, with_repository) = match tag {
        "sourceControl.signInStart" | "sourceControl.signInWait" | "sourceControl.signInCancel" => {
            (SETTINGS_WRITE, false)
        }
        "sourceControl.appAccess" | "sourceControl.starred" => (READ, true),
        "sourceControl.star" => (SOURCE_CONTROL_WRITE, true),
        _ => return None,
    };
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    let mut fields = vec!["provider", "host"];
    if with_repository {
        fields.push("repository");
    }
    for key in &fields {
        if let Err(reply) = super::non_blank_string(payload, key) {
            return Some(reply);
        }
    }
    let field = |key: &str| payload[key].as_str().unwrap_or_default().trim();
    let (provider, host, repository) = (field("provider"), field("host"), field("repository"));
    Some(match tag {
        "sourceControl.appAccess" => success(json!({"status": "signed-out"})),
        "sourceControl.starred" | "sourceControl.star" => success(json!(
            provider == "github"
                && star_request(state, host, repository, tag == "sourceControl.star").await
        )),
        _ => match sign_in(tag, provider, host) {
            Ok(value) => success(value),
            Err(error) => fail(error),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starred_path_takes_owner_and_name_only() {
        assert_eq!(
            starred_path("acme/widgets").as_deref(),
            Some("user/starred/acme/widgets")
        );
        assert_eq!(starred_path("acme/../x"), None);
        assert_eq!(starred_path("acme/.."), None);
        assert_eq!(starred_path("acme"), None);
        assert_eq!(starred_path("acme/"), None);
    }
}
