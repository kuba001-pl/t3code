//! `authenticationState.ts`: an ACP agent does not say whether it is signed in, so T3 remembers a
//! sign-in that worked for as long as the instance runs the same agent as the same user.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::acp_flavor::instance_env;

const PROFILE_VARIABLES: [&str; 4] = ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME"];

pub(super) struct Confirmed {
    path: PathBuf,
    binding: String,
}

impl Confirmed {
    pub(super) fn of(caches: &Path, instance_id: &str, instance: &Value) -> Self {
        let hash = |value: &Value| super::status_acp::sha256_hex(&value.to_string());
        let config = &instance["config"];
        let mut env = instance_env(instance);
        env.sort();
        let profiles: Vec<Option<String>> = PROFILE_VARIABLES
            .iter()
            .map(|name| {
                let own = env.iter().rfind(|(known, _)| known == name);
                own.map(|(_, value)| value.clone())
                    .or_else(|| std::env::var(name).ok())
            })
            .collect();
        let agent: Vec<&Value> = [
            "source",
            "agentId",
            "commandPath",
            "commandArgs",
            "distribution",
            "authMethodId",
        ]
        .map(|key| &config[key])
        .to_vec();
        Self {
            path: caches.join(format!("acp-auth-{}.json", hash(&json!(instance_id)))),
            binding: hash(&json!([agent, env, profiles])),
        }
    }

    pub(super) fn get(&self) -> bool {
        let saved: Option<Value> = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        let Some(saved) = saved else {
            return false;
        };
        if saved["binding"] != self.binding.as_str() {
            self.set(false);
            return false;
        }
        saved["authenticated"] == true
    }

    pub(super) fn set(&self, authenticated: bool) {
        let state = json!({"binding": self.binding, "authenticated": authenticated});
        if let Err(error) =
            crate::ownership::write_atomically(&self.path, state.to_string().as_bytes())
        {
            eprintln!("acp: could not save the sign-in: {error}");
        }
    }
}
