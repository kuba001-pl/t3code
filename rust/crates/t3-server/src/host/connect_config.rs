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
}
