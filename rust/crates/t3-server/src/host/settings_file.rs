//! `settings.json` as the server reads it (`decodeSettingsFile` in `serverSettings.ts`): comments
//! and trailing commas are allowed, MCP servers may be written the way other agents' configs write
//! them, and a file the schema refuses counts as the defaults with every opt-in switched off.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use regex::{Captures, Regex};
use serde_json::{Map, Value, json};

use super::settings::{defaults, strip_for_file};
use super::{managed_policy, settings_schema};

/// Settings that older versions kept under other keys, moved on the next load.
#[derive(Debug, Default)]
pub struct Legacy {
    pub providers: Option<Map<String, Value>>,
    pub bitbucket: Option<Value>,
    pub github: Option<Value>,
}

#[derive(Debug)]
pub struct SettingsFile {
    pub settings: Map<String, Value>,
    /// Only what differs from the built-in defaults.
    pub sparse: Map<String, Value>,
    pub legacy: Legacy,
    /// Why the schema refused the file. The file stays as it is for its owner to repair.
    pub failure: Option<String>,
}

/// `fromLenientJson`: JSON that may hold comments, trailing commas and a byte order mark.
pub fn parse_lenient(text: &str) -> Result<Value, String> {
    static COMMENTS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"("(?:[^"\\]|\\.)*")|//[^\r\n]*|/\*(?s:.*?)\*/"#).expect("comment pattern")
    });
    static COMMAS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"("(?:[^"\\]|\\.)*")|([\[{]\s*,)|,(\s*[}\]])"#).expect("comma pattern")
    });
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let kept = |found: &Captures<'_>, groups: &[usize]| {
        groups
            .iter()
            .any(|group| found.get(*group).is_some())
            .then(|| found[0].to_owned())
    };
    let bare = COMMENTS.replace_all(text, |found: &Captures<'_>| {
        kept(found, &[1]).unwrap_or_else(|| " ".to_owned())
    });
    let json = COMMAS.replace_all(&bare, |found: &Captures<'_>| {
        kept(found, &[1, 2])
            .or_else(|| found.get(3).map(|bracket| bracket.as_str().to_owned()))
            .unwrap_or_default()
    });
    serde_json::from_str(&json).map_err(|_| "Expected a valid JSON string".to_owned())
}

fn without_nulls(object: Vec<(&str, Option<Value>)>) -> Value {
    let kept = object
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value?)));
    Value::Object(kept.collect())
}

/// `{NAME: value}` as the list of named values T3 Code stores.
fn variables(values: Option<&Value>, sensitive: bool) -> Option<Value> {
    let Some(Value::Object(values)) = values else {
        return values.cloned();
    };
    let named = values.iter().map(|(name, value)| {
        if sensitive {
            json!({"name": name, "value": value, "sensitive": true})
        } else {
            json!({"name": name, "value": value})
        }
    });
    Some(named.collect())
}

/// `readMcpServerSnippet`: `{command, args, env}` or `{url, headers, oauth}` as T3's shape.
fn read_mcp_server(entry: &mut Value) {
    let Some(fields) = entry.as_object() else {
        return;
    };
    if fields.contains_key("transport") {
        return;
    }
    let transport = if fields.get("command").is_some_and(Value::is_string) {
        without_nulls(vec![
            ("type", Some(json!("stdio"))),
            ("command", fields.get("command").cloned()),
            ("args", fields.get("args").cloned()),
            ("env", variables(fields.get("env"), false)),
        ])
    } else if let Some(url) = ["url", "serverUrl"]
        .iter()
        .find_map(|key| fields.get(*key).filter(|url| url.is_string()))
    {
        let mut oauth = fields.get("oauth").cloned();
        if let Some(secret) = oauth
            .as_mut()
            .and_then(|oauth| oauth.get_mut("clientSecret"))
            .filter(|secret| secret.is_string())
        {
            *secret = json!({"value": secret.take(), "sensitive": true});
        }
        without_nulls(vec![
            ("type", Some(json!("http"))),
            ("url", Some(url.clone())),
            ("headers", variables(fields.get("headers"), true)),
            ("oauth", oauth),
        ])
    } else {
        return;
    };
    *entry = without_nulls(vec![
        ("enabled", fields.get("enabled").cloned()),
        ("transport", Some(transport)),
    ]);
}

fn read_mcp_servers(owner: &mut Map<String, Value>) {
    if let Some(Value::Object(servers)) = owner.get_mut("mcpServers") {
        servers.values_mut().for_each(read_mcp_server);
    }
}

/// `readInstanceBinaryPaths`: drivers read `config.binaryPath`, so one beside `driver` moves in.
fn read_binary_path(instance: &mut Value) {
    let Some(fields) = instance.as_object_mut() else {
        return;
    };
    if !fields.get("binaryPath").is_some_and(Value::is_string) {
        return;
    }
    let config = match fields.get("config") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(config)) if !config.contains_key("binaryPath") => config.clone(),
        Some(_) => return,
    };
    let mut config = config;
    if let Some(path) = fields.shift_remove("binaryPath") {
        config.insert("binaryPath".into(), path);
    }
    fields.insert("config".into(), Value::Object(config));
}

/// Retired token delivery reads as paragraphs, so one old value cannot reset every setting.
fn read_streaming_mode(owner: &mut Map<String, Value>) {
    if let Some(mode) = owner.get_mut("responseStreamingMode")
        && *mode == "token"
    {
        *mode = json!("paragraph");
    }
}

fn read_older_shapes(file: &mut Map<String, Value>) {
    read_mcp_servers(file);
    read_streaming_mode(file);
    if let Some(Value::Object(projects)) = file.get_mut("projectSettingsOverrides") {
        for overrides in projects.values_mut().filter_map(Value::as_object_mut) {
            read_mcp_servers(overrides);
            read_streaming_mode(overrides);
        }
    }
    if let Some(Value::Object(instances)) = file.get_mut("providerInstances") {
        instances.values_mut().for_each(read_binary_path);
    }
}

fn read_legacy(file: &Value) -> Result<Legacy, String> {
    let read = |key: &str| match file.get(key) {
        None => Ok(None),
        Some(Value::Object(fields)) => Ok(Some(fields.clone())),
        Some(_) => Err(format!("Expected object\n  at [\"{key}\"]")),
    };
    Ok(Legacy {
        providers: read("providers")?,
        bitbucket: read("bitbucket")?.map(Value::Object),
        github: read("github")?.map(Value::Object),
    })
}

/// The file may hold choices this server cannot read, so opt-in behaviour stays off.
fn cautious(mut settings: Map<String, Value>) -> Map<String, Value> {
    for (key, value) in [
        ("continueThreadsAfterServerUpdate", json!(false)),
        ("usageHistoryRetentionDays", json!("unlimited")),
        ("requireConnectDeviceApproval", json!(true)),
        ("enablePreviewTunnel", json!(false)),
        ("enableAgentBrowserAccess", json!(false)),
        ("defaultRuntimeMode", json!("approval-required")),
        ("sidebarAutoSettleAfterDays", Value::Null),
        ("sidebarAutoSettleOnMerge", json!(false)),
        ("promptSuggestionsEnabled", json!(false)),
    ] {
        settings.insert(key.into(), value);
    }
    settings
}

fn with_policy_defaults(mut file: Map<String, Value>) -> Map<String, Value> {
    if let Some(policy) = managed_policy::current() {
        policy.fill_defaults(&mut file);
    }
    file
}

impl SettingsFile {
    fn new(settings: Map<String, Value>, legacy: Legacy, failure: Option<String>) -> Self {
        let sparse = strip_for_file(
            &Value::Object(settings.clone()),
            Some(&Value::Object(defaults().clone())),
            true,
        );
        Self {
            sparse: match sparse {
                Some(Value::Object(sparse)) => sparse,
                _ => Map::new(),
            },
            settings,
            legacy,
            failure,
        }
    }

    fn missing() -> Self {
        let settings =
            settings_schema::decode_file(&Value::Object(with_policy_defaults(Map::new())));
        Self::new(
            settings.unwrap_or_else(|_| defaults().clone()),
            Legacy::default(),
            None,
        )
    }

    pub fn parse(text: &str) -> Self {
        let parsed = parse_lenient(text);
        let legacy = parsed.clone().and_then(|file| read_legacy(&file));
        let decoded = parsed.and_then(|file| {
            let file = match file {
                Value::Object(mut fields) => {
                    read_older_shapes(&mut fields);
                    Value::Object(with_policy_defaults(fields))
                }
                other => other,
            };
            settings_schema::decode_file(&file).map_err(|issues| issues.to_string())
        });
        match (decoded, legacy) {
            (Ok(settings), Ok(legacy)) => Self::new(settings, legacy, None),
            (Err(failure), legacy) => Self::new(
                cautious(Self::missing().settings),
                legacy.unwrap_or_default(),
                Some(failure),
            ),
            (_, Err(failure)) => Self::new(
                cautious(Self::missing().settings),
                Legacy::default(),
                Some(failure),
            ),
        }
    }
}

pub type Stamp = (SystemTime, u64, u64);

pub fn stamp(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::metadata(path).ok()?;
    Some((file.modified().ok()?, file.len(), file.ino()))
}

/// The settings file at `path`, read again only once it changed. A missing one reads as the
/// defaults.
pub fn load(path: &Path) -> std::io::Result<Arc<SettingsFile>> {
    type Loaded = HashMap<PathBuf, (Option<Stamp>, Arc<SettingsFile>)>;
    static LOADED: LazyLock<Mutex<Loaded>> = LazyLock::new(Mutex::default);
    let seen = stamp(path);
    let loaded = || {
        LOADED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    if let Some((known, file)) = loaded().get(path)
        && *known == seen
    {
        return Ok(file.clone());
    }
    let file = match std::fs::read(path) {
        Ok(bytes) => SettingsFile::parse(&String::from_utf8_lossy(&bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SettingsFile::missing(),
        Err(error) => return Err(error),
    };
    let file = Arc::new(file);
    if let Some(failure) = &file.failure {
        eprintln!(
            "failed to parse settings.json, using defaults: {} ({failure})",
            path.display()
        );
    }
    loaded().insert(path.to_owned(), (seen, file.clone()));
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_the_schema_refuses_switches_opt_ins_off() {
        for text in [
            "",
            "[]",
            r#"{"enablePreviewTunnel": "yes"}"#,
            r#"{"providers": 5}"#,
        ] {
            let file = SettingsFile::parse(text);
            assert!(file.failure.is_some(), "{text}");
            assert_eq!(file.settings["enablePreviewTunnel"], false);
            assert_eq!(file.settings["defaultRuntimeMode"], "approval-required");
            assert_eq!(file.sparse["enableAgentBrowserAccess"], false);
        }
    }

    #[test]
    fn comments_and_borrowed_mcp_servers_are_read() {
        let file = SettingsFile::parse(
            r#"{ // "not a string
              "mcpServers": {
                "docs": {"url": "https://a//b", "headers": {"Authorization": "x"},},
                "files": {"command": "npx", "env": {"A": "1"}},
              }, /* , */
            }"#,
        );
        assert_eq!(file.failure, None);
        let servers = &file.settings["mcpServers"];
        assert_eq!(servers["docs"]["transport"]["url"], "https://a//b");
        assert_eq!(
            servers["docs"]["transport"]["headers"][0]["sensitive"],
            true
        );
        assert_eq!(servers["files"]["transport"]["env"][0]["value"], "1");
    }
}
