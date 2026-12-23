//! `t3 policy` (`cli/policy.ts`, `policy/policyTemplates.ts`): the administrator's managed policy,
//! as installed, as a draft, and as deployment templates.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::host::managed_policy::{self, Policy};
use crate::workspace::paths::expand_home;

use super::parser::Args;
use super::{Failure, Outcome, home, running_server};

const ADMX: &str = include_str!("policy/t3code.admx");
const ADML: &str = include_str!("policy/t3code.adml");
const SETTINGS: &str = include_str!("policy/settings.txt");

pub fn run(command: &str, args: &Args) -> Outcome {
    match command {
        "show" => show(args),
        "check" => {
            let policy = load_named(&args.owned("file").unwrap_or_default())?;
            println!("{}", describe(policy.as_ref()));
            Ok(())
        }
        "settings" => {
            print!("{SETTINGS}");
            Ok(())
        }
        "templates" => templates(args),
        _ => Err(Failure::Help(Vec::new())),
    }
}

fn load(path: &str) -> Result<Option<Policy>, Failure> {
    managed_policy::load(path).map_err(|message| Failure::error("ManagedPolicyFileError", message))
}

/// A file the user named: a missing one is an error, not an unmanaged machine.
fn load_named(file: &str) -> Result<Option<Policy>, Failure> {
    let path = expand_home(file);
    if !Path::new(&path).exists() {
        return Err(Failure::User(format!("No policy file at {file}.")));
    }
    load(&path)
}

fn describe(policy: Option<&Policy>) -> String {
    let Some(policy) = policy else {
        return "No managed policy on this machine. Every setting belongs to the user.\n".into();
    };
    let document = &policy.document;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut lines = vec![format!(
        "Managed by {} ({}, fingerprint {}).",
        text(&document["organization"]),
        policy.path,
        text(&policy.loaded()["fingerprint"])
    )];
    if let Some(support) = document["supportUrl"].as_str() {
        lines.push(format!("Support: {support}"));
    }
    lines.push(String::new());
    match document["settings"].as_object() {
        Some(settings) if !settings.is_empty() => {
            lines.push("Settings:".into());
            lines.extend(settings.iter().map(|(path, setting)| {
                let how = if setting["locked"] == true {
                    "locked"
                } else {
                    "default"
                };
                format!("  {path} = {} ({how})", setting["value"])
            }));
        }
        _ => lines.push("No managed settings.".into()),
    }
    if let Some(limits) = document.get("limits") {
        let limits = format!("{limits:#}");
        lines.extend([String::new(), "Limits:".into(), limits]);
    }
    lines.join("\n") + "\n"
}

fn show(args: &Args) -> Outcome {
    let policy = load(&managed_policy::path())?;
    println!("{}", describe(policy.as_ref()));
    let config = home::config(args, true)?;
    println!("{}", describe_running(&config.state_dir, policy.as_ref()));
    Ok(())
}

/// Whether the running server loaded the installed policy, which waits for a restart.
fn describe_running(state_dir: &Path, installed: Option<&Policy>) -> String {
    let Some(state) = running_server::live_runtime_state(state_dir) else {
        return "No T3 Code server is running from this T3 home. The installed policy applies when one starts.".into();
    };
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let server = format!(
        "The running server (pid {}, started {})",
        state["pid"],
        text(&state["startedAt"])
    );
    let Some(loaded) = state.get("managedPolicy") else {
        return format!(
            "{server} does not report which policy it loaded. Restart it to apply the installed policy."
        );
    };
    let installed = installed.map_or(Value::Null, |policy| policy.loaded()["fingerprint"].clone());
    if loaded["fingerprint"] == installed {
        return if loaded.is_null() {
            format!("{server} runs without a policy, as installed.")
        } else {
            format!("{server} loaded this policy.")
        };
    }
    let what = if loaded.is_null() {
        "no policy".to_owned()
    } else {
        format!(
            "{}'s policy from {} (fingerprint {})",
            text(&loaded["organization"]),
            text(&loaded["source"]),
            text(&loaded["fingerprint"])
        )
    };
    format!("{server} loaded {what}. Restart T3 Code to apply the installed policy.")
}

fn templates(args: &Args) -> Outcome {
    let directory = args.text("directory").unwrap_or_default();
    if directory.trim().is_empty() {
        return Err(Failure::User(
            "The output directory cannot be empty.".into(),
        ));
    }
    let named = match args.text("policy") {
        Some(file) => load_named(file)?,
        None => None,
    };
    let document = named.map_or_else(
        || {
            json!({
                "schemaVersion": 1,
                "organization": "Example Corp",
                "limits": {
                    "maxRuntimeMode": "auto-accept-edits",
                    "clients": ["desktop"],
                    "telemetry": false,
                },
            })
        },
        |policy| policy.document,
    );
    let uuid = || uuid::Uuid::new_v4().to_string();
    let profile = macos_profile(&document, &uuid(), &uuid()).map_err(Failure::User)?;
    let output = PathBuf::from(expand_home(directory));
    let files = [
        (output.join("windows").join("t3code.admx"), ADMX),
        (
            output.join("windows").join("en-US").join("t3code.adml"),
            ADML,
        ),
        (output.join("macos").join("t3code.mobileconfig"), &profile),
    ];
    for (file, contents) in files {
        let written = file
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&file, contents));
        written.map_err(|error| Failure::error("PlatformError", error))?;
        println!("{}", file.display());
    }
    Ok(())
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        // An XML parser normalizes a literal carriage return.
        .replace('\r', "&#13;")
}

fn plist(value: &Value, indent: &str) -> String {
    let inner = format!("{indent}  ");
    match value {
        Value::String(text) => format!("{indent}<string>{}</string>", escape_xml(text)),
        Value::Bool(value) => format!("{indent}<{value} />"),
        Value::Number(number) => {
            let tag = if number.as_f64().is_some_and(|number| number.fract() == 0.0) {
                "integer"
            } else {
                "real"
            };
            format!("{indent}<{tag}>{number}</{tag}>")
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(|item| plist(item, &inner)).collect();
            format!("{indent}<array>\n{}\n{indent}</array>", items.join("\n"))
        }
        Value::Object(entries) => {
            let entries: Vec<String> = entries
                .iter()
                .map(|(key, item)| {
                    let key = escape_xml(key);
                    format!("{inner}<key>{key}</key>\n{}", plist(item, &inner))
                })
                .collect();
            format!("{indent}<dict>\n{}\n{indent}</dict>", entries.join("\n"))
        }
        Value::Null => String::new(),
    }
}

/// Where `value` holds a `null`.
fn null_path(value: &Value, path: &mut Vec<String>) -> bool {
    let children: Vec<(String, &Value)> = match value {
        Value::Null => return true,
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, item)| (index.to_string(), item))
            .collect(),
        Value::Object(entries) => entries
            .iter()
            .map(|(key, item)| (key.clone(), item))
            .collect(),
        _ => return false,
    };
    children.into_iter().any(|(key, item)| {
        path.push(key);
        let found = null_path(item, path);
        if !found {
            path.pop();
        }
        found
    })
}

/// A device configuration profile that installs `document`, or why there cannot be one.
fn macos_profile(document: &Value, profile: &str, payload: &str) -> Result<String, String> {
    // A plist has no null, and a setting may be locked empty.
    let mut empty = Vec::new();
    if null_path(document, &mut empty) {
        if empty[0] == "settings" && empty.last().is_some_and(|last| last == "value") {
            empty.pop();
        }
        return Err(format!(
            "{} is null, which a configuration profile cannot hold; deploy this policy as a file.",
            empty.join(".")
        ));
    }
    let organization = document["organization"].as_str().unwrap_or_default();
    let mut content = json!({
        "PayloadDisplayName": "T3 Code policy",
        "PayloadIdentifier": format!("com.t3tools.t3code.policy.{payload}"),
        "PayloadType": "com.t3tools.t3code",
        "PayloadUUID": payload,
        "PayloadVersion": 1,
    });
    if let Some(content) = content.as_object_mut() {
        content.extend(document.as_object().cloned().unwrap_or_else(Map::new));
    }
    let profile = json!({
        "PayloadContent": [content],
        "PayloadDescription": "Configures T3 Code for every user on this Mac.",
        "PayloadDisplayName": format!("T3 Code policy for {organization}"),
        "PayloadIdentifier": "com.t3tools.t3code.policy",
        "PayloadOrganization": organization,
        "PayloadScope": "System",
        "PayloadType": "Configuration",
        "PayloadUUID": profile,
        "PayloadVersion": 1,
    });
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n{}\n</plist>\n",
        plist(&profile, "")
    ))
}
