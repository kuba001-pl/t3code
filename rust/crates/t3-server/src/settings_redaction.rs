//! `redactServerSettingsForClient` (`apps/server/src/serverSettings.ts`): what a client may see of
//! `settings.json`. Every credential field is blanked (or masked), sensitive environment and MCP
//! variables are emptied, and observability URLs lose their userinfo and query values.
//!
//! The secret field lists mirror `secretSettingsFields(...)` of each settings schema; they are
//! static because the schemas are, and a test pins them.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

/// Shown in place of a saved credential (`SECRET_REDACTED`).
pub const SECRET_REDACTED: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

/// What the socket's client said it can decode (`clientCapabilities`).
#[derive(Debug, Clone, Copy, Default)]
pub struct SettingsClient {
    /// Decodes `{provider, reference}` in credential fields; otherwise they show as a saved secret.
    pub secret_references: bool,
    /// Decodes every usage-limit source kind, not just `cliproxy`.
    pub http_usage_limit_sources: bool,
}

impl SettingsClient {
    pub fn from_capabilities(capabilities: &str) -> Self {
        let has = |name| capabilities.split(',').any(|c| c.trim() == name);
        Self {
            secret_references: has("settingsSecretReferences"),
            http_usage_limit_sources: has("httpUsageLimitSources"),
        }
    }
}

pub(crate) fn provider_secret_fields(driver: &str) -> &'static [&'static str] {
    match driver {
        "antigravity" => &["apiKey"],
        "opencode" => &["serverPassword"],
        _ => &[],
    }
}

pub(crate) fn source_control_secret_fields(kind: &str) -> &'static [&'static str] {
    match kind {
        "github" | "tanstack-source" => &["tokens", "signIns"],
        "gitcafe" => &["token"],
        "bitbucket" => &["accessToken", "apiToken"],
        _ => &[],
    }
}

pub(crate) const USAGE_LIMIT_SECRET_FIELDS: &[&str] = &["managementKey"];
pub(crate) const TEXT_GENERATOR_SECRET_FIELDS: &[&str] = &["apiKey"];
pub(crate) const VOICE_SECRET_FIELDS: &[&str] = &["openai", "xai", "openrouter", "elevenlabs"];
pub(crate) const EAS_DEVICE_HOST_SECRET_FIELDS: &[&str] = &["accessToken"];
pub(crate) const SIMLOCK_DEVICE_HOST_SECRET_FIELDS: &[&str] = &["agentToken"];
const OBSERVABILITY_URLS: &[&str] = &["otlpTracesUrl", "otlpMetricsUrl", "otlpLogsUrl"];
/// Secret provider kinds whose `config` this server knows the shape of.
const KNOWN_SECRET_PROVIDER_KINDS: &[&str] = &["one_password"];

pub fn redact(settings: &Map<String, Value>, client: SettingsClient) -> Map<String, Value> {
    let mut out = settings.clone();
    if let Some(Value::Object(instances)) = out.get_mut("providerInstances") {
        for instance in instances.values_mut().filter_map(Value::as_object_mut) {
            let driver = instance
                .get("driver")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if let Some(Value::Object(config)) = instance.get_mut("config") {
                redact_fields(config, provider_secret_fields(&driver), client);
            }
            if let Some(Value::Array(environment)) = instance.get_mut("environment") {
                environment.iter_mut().for_each(redact_environment_variable);
            }
        }
    }
    if let Some(Value::Object(hosts)) = out.get_mut("sourceControlHosts") {
        for (kind, fields) in hosts.iter_mut() {
            if let Value::Object(fields) = fields {
                redact_fields(fields, source_control_secret_fields(kind), client);
            }
        }
    }
    for (key, fields) in [
        ("usageLimitSources", USAGE_LIMIT_SECRET_FIELDS),
        ("textGenerators", TEXT_GENERATOR_SECRET_FIELDS),
    ] {
        if let Some(Value::Object(entries)) = out.get_mut(key) {
            for entry in entries.values_mut().filter_map(Value::as_object_mut) {
                redact_fields(entry, fields, client);
            }
        }
    }
    for (key, fields) in [
        ("easDeviceHosts", EAS_DEVICE_HOST_SECRET_FIELDS),
        ("simlockDeviceHosts", SIMLOCK_DEVICE_HOST_SECRET_FIELDS),
    ] {
        if let Some(Value::Array(hosts)) = out.get_mut(key) {
            for host in hosts.iter_mut().filter_map(Value::as_object_mut) {
                redact_fields(host, fields, client);
            }
        }
    }
    if let Some(Value::Object(credentials)) = out.get_mut("cloudSpeechCredentials") {
        redact_fields(credentials, VOICE_SECRET_FIELDS, client);
    }
    if let Some(Value::Object(observability)) = out.get_mut("observability") {
        for key in OBSERVABILITY_URLS {
            if let Some(Value::String(url)) = observability.get_mut(*key) {
                *url = redact_url(url);
            }
        }
    }
    if let Some(Value::Object(providers)) = out.get_mut("secretProviders") {
        for entry in providers.values_mut().filter_map(Value::as_object_mut) {
            let known = entry
                .get("kind")
                .and_then(Value::as_str)
                .is_some_and(|kind| KNOWN_SECRET_PROVIDER_KINDS.contains(&kind));
            if !known {
                entry.remove("config");
            }
        }
    }
    if !client.http_usage_limit_sources
        && let Some(Value::Object(sources)) = out.get_mut("usageLimitSources")
    {
        sources.retain(|_, source| source.get("kind").and_then(Value::as_str) == Some("cliproxy"));
    }
    if let Some(Value::Object(servers)) = out.get_mut("mcpServers") {
        servers.values_mut().for_each(redact_mcp_server);
    }
    if let Some(Value::Object(overrides)) = out.get_mut("projectSettingsOverrides") {
        for project in overrides.values_mut().filter_map(Value::as_object_mut) {
            if let Some(Value::Object(servers)) = project.get_mut("mcpServers") {
                servers.values_mut().for_each(redact_mcp_server);
            }
        }
    }
    out
}

/// `{provider, reference}`: names where a secret lives; not itself a secret.
pub(crate) fn is_secret_reference(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == 2
            && object.get("provider").is_some_and(Value::is_string)
            && object.get("reference").is_some_and(Value::is_string)
    })
}

fn mask(value: &str) -> Value {
    Value::String(if value.is_empty() {
        String::new()
    } else {
        SECRET_REDACTED.to_owned()
    })
}

/// A credential is a string, a reference, or `{serverHost: string}` for per-host credentials.
fn redact_fields(fields: &mut Map<String, Value>, secret_fields: &[&str], client: SettingsClient) {
    for field in secret_fields {
        let Some(value) = fields.get_mut(*field) else {
            continue;
        };
        if is_secret_reference(value) {
            if !client.secret_references {
                *value = Value::String(SECRET_REDACTED.to_owned());
            }
            continue;
        }
        match value {
            Value::String(secret) => *value = mask(secret),
            Value::Object(per_host) => {
                for entry in per_host.values_mut() {
                    if let Value::String(secret) = entry {
                        *entry = mask(secret);
                    } else if is_secret_reference(entry) && !client.secret_references {
                        *entry = Value::String(SECRET_REDACTED.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
}

/// Provider environment variables: a sensitive literal is emptied and flagged as saved.
fn redact_environment_variable(variable: &mut Value) {
    let Some(variable) = variable.as_object_mut() else {
        return;
    };
    let had_redacted = variable.remove("valueRedacted") == Some(Value::Bool(true));
    let sensitive = variable.get("sensitive").and_then(Value::as_bool) == Some(true);
    match variable.get("value") {
        Some(Value::String(value)) if sensitive => {
            let saved = !value.is_empty() || had_redacted;
            variable.insert("value".into(), Value::String(String::new()));
            if saved {
                variable.insert("valueRedacted".into(), Value::Bool(true));
            }
        }
        Some(Value::String(_)) => {}
        // A reference is kept as written; anything else unexpected is dropped rather than sent.
        Some(value) if is_secret_reference(value) => {}
        _ => {
            variable.insert("value".into(), Value::String(String::new()));
        }
    }
}

/// `redactMcpServerSecrets`: stdio `env`, HTTP `headers` and the OAuth `clientSecret`.
fn redact_mcp_server(entry: &mut Value) {
    let Some(transport) = entry.get_mut("transport").and_then(Value::as_object_mut) else {
        return;
    };
    for key in ["env", "headers"] {
        if let Some(Value::Array(variables)) = transport.get_mut(key) {
            variables.iter_mut().for_each(redact_mcp_variable);
        }
    }
    if let Some(secret) = transport
        .get_mut("oauth")
        .and_then(|oauth| oauth.get_mut("clientSecret"))
    {
        redact_mcp_variable(secret);
    }
}

fn redact_mcp_variable(variable: &mut Value) {
    let Some(variable) = variable.as_object_mut() else {
        return;
    };
    let had_redacted = variable.remove("valueRedacted") == Some(Value::Bool(true));
    // Unknown sensitivity counts as sensitive: never send what we can't classify.
    if variable.get("sensitive").and_then(Value::as_bool) == Some(false) {
        return;
    }
    let saved = had_redacted
        || variable
            .get("value")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty());
    variable.insert("value".into(), Value::String(String::new()));
    if saved {
        variable.insert("valueRedacted".into(), Value::Bool(true));
    }
}

/// Effect's `redactUrl`: userinfo and every query value become `REDACTED`. It reads the text, not a
/// parsed URL, so an address no parser accepts loses its secrets too.
pub fn redact_url(raw: &str) -> String {
    static AUTHORITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:(https?|ftp|wss?):[/\\]*|[a-z][a-z\d+.-]*://|[/\\]{2,})")
            .expect("authority pattern")
    });
    // Tabs and newlines inside an address, and what precedes it, do not count to a URL parser.
    let mut plain = String::new();
    let mut offsets = Vec::new();
    for (at, c) in raw.char_indices() {
        if matches!(c, '\t' | '\n' | '\r') || (plain.is_empty() && c <= ' ') {
            continue;
        }
        offsets.extend(std::iter::repeat_n(at, c.len_utf8()));
        plain.push(c);
    }
    let mut url = raw.to_owned();
    if let Some(found) = AUTHORITY.captures(&plain) {
        let start = found[0].len();
        let special = found.get(1).is_some() || !found[0].contains(':');
        let rest = &plain[start..];
        let end = rest
            .find(|c| matches!(c, '/' | '?' | '#') || (special && c == '\\'))
            .unwrap_or(rest.len());
        if let Some(at) = rest[..end].rfind('@') {
            url = format!(
                "{}REDACTED:REDACTED{}",
                &raw[..offsets[start]],
                &raw[offsets[start + at]..]
            );
        }
    }
    let (address, hash) = url.split_at(url.find('#').unwrap_or(url.len()));
    let Some((address, query)) = address.split_once('?') else {
        return url;
    };
    let query: Vec<String> = query
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((name, _)) => format!("{name}=REDACTED"),
            None => part.to_owned(),
        })
        .collect();
    format!("{address}?{}{hash}", query.join("&"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn as_map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn no_credential_reaches_a_client() {
        let settings = as_map(json!({
            "providerInstances": {
                "ag": {"driver": "antigravity", "config": {"apiKey": "sk-1", "model": "m"},
                       "environment": [
                           {"name": "TOKEN", "value": "t", "sensitive": true},
                           {"name": "MODE", "value": "fast", "sensitive": false}
                       ]},
                "oc": {"driver": "opencode", "config": {"serverPassword": {"a.example": "pw"}}}
            },
            "sourceControlHosts": {"github": {"tokens": {"github.com": "ghp_x"}, "enabled": true}},
            "usageLimitSources": {"u": {"kind": "cliproxy", "managementKey": "k"},
                                  "h": {"kind": "http", "managementKey": "k2"}},
            "textGenerators": {"g": {"apiKey": "sk-2"}},
            "easDeviceHosts": [{"id": "e", "accessToken": "eas"}],
            "simlockDeviceHosts": [{"id": "s", "agentToken": "sim"}],
            "cloudSpeechCredentials": {"openai": "sk-3", "xai": ""},
            "observability": {"otlpTracesUrl": "https://u:p@otel.example.com/v1?token=abc&x=1"},
            "secretProviders": {"p": {"kind": "vault", "config": {"token": "v"}},
                                "o": {"kind": "one_password", "config": {"account": "a"}}},
            "mcpServers": {"m": {"transport": {"type": "http", "headers": [
                {"name": "Authorization", "value": "Bearer z", "sensitive": true}],
                "oauth": {"clientSecret": {"value": "cs", "sensitive": true}}}}},
            "projectSettingsOverrides": {"p1": {"mcpServers": {"n": {"transport": {"type": "stdio",
                "env": [{"name": "KEY", "value": "secret", "sensitive": true}]}}}}}
        }));
        let out = Value::Object(redact(
            &settings,
            SettingsClient {
                secret_references: true,
                http_usage_limit_sources: false,
            },
        ));
        let text = out.to_string();
        for secret in [
            "sk-1",
            "\"t\"",
            "\"pw\"",
            "ghp_x",
            "\"k\"",
            "\"k2\"",
            "sk-2",
            "\"eas\"",
            "\"sim\"",
            "sk-3",
            "abc",
            "u:p",
            "\"v\"",
            "Bearer z",
            "\"cs\"",
            "\"secret\"",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert_eq!(out["providerInstances"]["ag"]["config"]["model"], "m");
        assert_eq!(
            out["providerInstances"]["ag"]["environment"][1]["value"],
            "fast"
        );
        assert_eq!(
            out["providerInstances"]["ag"]["environment"][0]["valueRedacted"],
            true
        );
        assert_eq!(out["cloudSpeechCredentials"]["openai"], SECRET_REDACTED);
        assert_eq!(out["cloudSpeechCredentials"]["xai"], "");
        assert_eq!(out["secretProviders"]["o"]["config"]["account"], "a");
        assert!(out["usageLimitSources"].get("h").is_none());
        assert_eq!(
            out["observability"]["otlpTracesUrl"],
            "https://REDACTED:REDACTED@otel.example.com/v1?token=REDACTED&x=REDACTED"
        );
    }

    #[test]
    fn references_survive_only_for_clients_that_decode_them() {
        let settings = as_map(json!({"textGenerators": {"g": {"apiKey":
            {"provider": "op", "reference": "op://vault/item"}}}}));
        let modern = redact(
            &settings,
            SettingsClient::from_capabilities("settingsSecretReferences"),
        );
        assert_eq!(modern["textGenerators"]["g"]["apiKey"]["provider"], "op");
        let legacy = redact(&settings, SettingsClient::default());
        assert_eq!(legacy["textGenerators"]["g"]["apiKey"], SECRET_REDACTED);
    }
}
