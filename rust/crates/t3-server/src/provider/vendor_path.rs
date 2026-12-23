//! Where the vendors' install scripts put their CLIs (`packages/shared/src/vendorCliInstall.ts`):
//! no script changes the PATH of a server that already runs, so Codex and Claude get the folder
//! after the entries of their own, and so do the terminals people sign in from.

use serde_json::{Map, Value, json};

use super::acp_flavor::instance_env;
use super::codex_home::Layout;
use super::codex_managed::is_managed;
use crate::orchestration::str_field;

type Env = Vec<(String, String)>;

fn value(env: &[(String, String)], name: &str) -> Option<String> {
    let own = env.iter().rev().find(|(key, _)| key == name);
    own.map(|(_, value)| value.clone())
        .or_else(|| std::env::var(name).ok())
}

/// `withVendorCliInstallPath`: the PATH with the folder, `None` when nothing changes.
fn extended(path: &str, env: &[(String, String)]) -> Option<String> {
    let home = value(env, "HOME").map(|home| home.trim().to_owned());
    let home = home.filter(|home| !home.is_empty())?;
    let folder = format!("{home}/.local/bin");
    let has = |entry: &str| entry.trim_end_matches(['/', '\\']) == folder.trim_end_matches('/');
    (!path.split(':').any(has)).then(|| format!("{path}:{folder}"))
}

/// Adds the folder to the PATH of an environment over the server's own.
pub(super) fn append(env: &mut Env) {
    if let Some(path) = value(env, "PATH").and_then(|path| extended(&path, env)) {
        env.push(("PATH".to_owned(), path));
    }
}

/// `resolveProviderInstanceTerminalEnvironment`: what a terminal opened for an instance adds to
/// the server's variables, and the ones it must not inherit.
pub(crate) fn terminal(
    settings: &Map<String, Value>,
    instance_id: &str,
    given: &Value,
) -> Result<(Value, Vec<String>), Value> {
    let instances = settings.get("providerInstances");
    let configured = instances.and_then(|instances| instances.get(instance_id));
    let built_in = crate::server_config::is_default_instance(instance_id);
    let Some(mut instance) = configured
        .cloned()
        .or_else(|| built_in.then(|| json!({"driver": instance_id})))
    else {
        return Err(json!({"_tag": "TerminalProviderInstanceNotFoundError",
            "providerInstanceId": instance_id}));
    };
    super::expand_home_paths(&mut instance);
    let own = instance_env(&instance);
    let mut env: Env = given
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
        .collect();
    let unset: Vec<String> = instance["environment"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|variable| !variable["value"].is_string())
        .filter_map(|variable| str_field(variable, "name").map(str::to_owned))
        .collect();
    env.retain(|(name, _)| !unset.contains(name));
    env.extend(own.iter().cloned());
    let vendor = match str_field(&instance, "driver") {
        Some("codex") => {
            if let Some(home) = Layout::of(&instance).effective {
                env.push(("CODEX_HOME".to_owned(), home.display().to_string()));
            }
            !is_managed(&instance)
        }
        Some("claudeAgent") => {
            let home = str_field(&instance["config"], "homePath").map(str::trim);
            if let Some(home) = home.filter(|home| !home.is_empty()) {
                let home = super::codex::expand_home(home);
                env.push(("CLAUDE_CONFIG_DIR".to_owned(), home));
            }
            true
        }
        Some("antigravity") => true,
        _ => false,
    };
    if vendor && let Some(path) = value(&env, "PATH") {
        let path = extended(&path, &own).unwrap_or(path);
        env.push(("PATH".to_owned(), path));
    }
    let env: Map<String, Value> = env
        .into_iter()
        .map(|(name, value)| (name, json!(value)))
        .collect();
    Ok((Value::Object(env), unset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_terminal_uses_the_instances_home_and_no_secret() {
        let settings = json!({"providerInstances": {"work": {"driver": "codex",
            "config": {"homePath": "/homes/work"},
            "environment": [{"name": "HOME", "value": "/home/me"}, {"name": "PATH", "value": "/bin"},
                {"name": "KEY", "value": {"secretRef": "vault"}}]}}});
        let settings = settings.as_object().unwrap();
        let (env, unset) = terminal(settings, "work", &json!({"KEY": "x", "A": "1"})).unwrap();
        let expected = json!({"A": "1", "HOME": "/home/me", "PATH": "/bin:/home/me/.local/bin",
            "CODEX_HOME": "/homes/work"});
        assert_eq!(env, expected);
        assert_eq!(unset, ["KEY"]);
        assert!(terminal(settings, "gone", &Value::Null).is_err());
    }
}
