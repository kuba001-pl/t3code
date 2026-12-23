//! Whether and where this build reaches T3 Connect (`cloud/publicConfig.ts`): the variables of the
//! environment, else the values the build was given.

const RELAY_URL: Option<&str> = option_env!("T3CODE_RELAY_URL");
const CLERK_PUBLISHABLE_KEY: Option<&str> = option_env!("T3CODE_CLERK_PUBLISHABLE_KEY");
const CLERK_CLI_OAUTH_CLIENT_ID: Option<&str> = option_env!("T3CODE_CLERK_CLI_OAUTH_CLIENT_ID");

fn value(name: &str, built: Option<&str>) -> Option<String> {
    let text = |value: &str| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    std::env::var(name)
        .ok()
        .and_then(|value| text(&value))
        .or_else(|| text(built?))
}

/// `normalizeSecureRelayUrl`: the origin of an HTTPS address that is nothing more than one.
pub fn secure_relay_origin(value: &str) -> Option<String> {
    let url = url::Url::parse(value.trim()).ok()?;
    let bare = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none_or(str::is_empty)
        && url.query().is_none_or(str::is_empty)
        && url.fragment().is_none_or(str::is_empty)
        && url.path().bytes().all(|byte| byte == b'/');
    bare.then(|| url.origin().ascii_serialization())
}

/// `relayUrlConfig`: unlike [`configured`], a bad address in the environment is not made up for by
/// the one of the build.
pub fn relay_url() -> Option<String> {
    match std::env::var("T3CODE_RELAY_URL") {
        Ok(value) if !value.is_empty() => secure_relay_origin(&value),
        _ => secure_relay_origin(RELAY_URL?),
    }
}

pub const LOOPBACK_PORT: u16 = 34338;
pub const LOOPBACK_REDIRECT_URI: &str = "http://127.0.0.1:34338/callback";
pub const OAUTH_SCOPES: &str = "openid profile email offline_access";
const HOSTED_APP_URL: &str = "https://app.t3.codes";
const NIGHTLY_HOSTED_APP_URL: &str = "https://nightly.app.t3.codes";

/// `cloudCliOAuthConfig`: how the command line signs in.
pub struct OAuth {
    pub token_endpoint: String,
    pub device_authorization_endpoint: String,
    pub client_id: String,
}

/// `makePublicValueConfig`.
fn required(name: &str, built: Option<&str>) -> Result<String, String> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Ok(value.trim().to_owned()),
        _ => built
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("{name} is not configured")),
    }
}

pub fn oauth() -> Result<OAuth, String> {
    let key = required("T3CODE_CLERK_PUBLISHABLE_KEY", CLERK_PUBLISHABLE_KEY)?;
    let client_id = required(
        "T3CODE_CLERK_CLI_OAUTH_CLIENT_ID",
        CLERK_CLI_OAUTH_CLIENT_ID,
    )?;
    let frontend = clerk_frontend_url(&key).ok_or(
        "Failed to derive Clerk Frontend API URL from the publishable key.",
    )?;
    Ok(OAuth {
        token_endpoint: format!("{frontend}/oauth/token"),
        device_authorization_endpoint: format!("{frontend}/oauth/device_authorization"),
        client_id,
    })
}

/// `clerkFrontendApiUrlFromPublishableKey`: `pk_test_` and the host in Base64, ended by `$`.
fn clerk_frontend_url(key: &str) -> Option<String> {
    use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
    use base64::{Engine as _, alphabet, engine::DecodePaddingMode};
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let encoded = key.splitn(3, '_').nth(2)?;
    let host = String::from_utf8(LENIENT.decode(encoded).ok()?).ok()?;
    let host = host.strip_suffix('$').unwrap_or(&host);
    if host.is_empty() || host.contains('/') {
        return None;
    }
    let url = format!("https://{host}");
    url::Url::parse(&url).ok().map(|_| url)
}

fn hosted_url(default: &str) -> Result<String, String> {
    let value = required("T3CODE_HOSTED_APP_URL", Some(default))?;
    url::Url::parse(&value)
        .ok()
        .filter(|url| {
            let loopback = url.scheme() == "http"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
            (url.scheme() == "https" || loopback)
                && url.path() == "/"
                && url.query().is_none_or(str::is_empty)
                && url.fragment().is_none_or(str::is_empty)
        })
        .map(|url| url.origin().ascii_serialization())
        .ok_or_else(|| {
            "Hosted app URL must be an absolute HTTPS origin (or HTTP loopback origin).".to_owned()
        })
}

/// `hostedAppUrlConfig`: where the command line's sign-in starts.
pub fn hosted_app_url() -> Result<String, String> {
    hosted_url(HOSTED_APP_URL)
}

/// `agentApprovalAppUrlConfig`: where sign-ins of agents on the T3 Connect address are approved.
pub fn agent_approval_app_url() -> Result<String, String> {
    hosted_url(if option_env!("T3CODE_BUILD_CHANNEL") == Some("nightly") {
        NIGHTLY_HOSTED_APP_URL
    } else {
        HOSTED_APP_URL
    })
}

/// `hasCloudPublicConfig`.
pub fn configured() -> bool {
    let relay = std::env::var("T3CODE_RELAY_URL")
        .ok()
        .and_then(|value| secure_relay_origin(&value))
        .or_else(|| secure_relay_origin(RELAY_URL?));
    relay.is_some()
        && value("T3CODE_CLERK_PUBLISHABLE_KEY", CLERK_PUBLISHABLE_KEY).is_some()
        && value(
            "T3CODE_CLERK_CLI_OAUTH_CLIENT_ID",
            CLERK_CLI_OAUTH_CLIENT_ID,
        )
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relay_is_only_ever_an_https_origin() {
        let origin = secure_relay_origin(" https://relay.example/ ");
        assert_eq!(origin.as_deref(), Some("https://relay.example"));
        for bad in [
            "http://relay.example",
            "https://user@relay.example",
            "https://relay.example/path",
            "https://relay.example?x=1",
            "relay.example",
        ] {
            assert_eq!(secure_relay_origin(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_publishable_key_names_the_sign_in_server() {
        // "clerk.example.com$"
        let url = clerk_frontend_url("pk_test_Y2xlcmsuZXhhbXBsZS5jb20k");
        assert_eq!(url.as_deref(), Some("https://clerk.example.com"));
        assert_eq!(clerk_frontend_url("pk_test_"), None);
        // "a.example/b$"
        assert_eq!(clerk_frontend_url("pk_test_YS5leGFtcGxlL2Ik"), None);
    }
}
