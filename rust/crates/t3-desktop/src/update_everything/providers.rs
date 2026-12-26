//! Updates of the agents' programs on every machine (`ProviderUpdatesAction.tsx`,
//! `ProviderUpdateLaunchNotification.logic.ts`).

use futures_util::future::join_all;
use gpui_kit::{App, Entity, Task};
use serde_json::{Value, json};
use t3_client::t3_protocol::config::ServerProvider;
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{CallError, Client};

use crate::i18n::t;
use crate::session::Session;
use crate::session::machine::Machine;
use crate::settings::pages::providers::driver_label;
use crate::toast::{self, Kind, Toast};

/// The one provider of a driver that is asked to update for all of them.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    driver: String,
    instance: String,
    pub name: String,
}

fn advisory(provider: &ServerProvider) -> &Value {
    provider
        .extra
        .get("versionAdvisory")
        .unwrap_or(&Value::Null)
}

fn is_behind(provider: &ServerProvider) -> bool {
    let known = provider.extra.get("compatibilityAdvisory");
    let known = known.and_then(|known| known["latestVersionStatus"].as_str());
    let advisory = advisory(provider);
    provider.enabled
        && !matches!(known, Some("broken" | "unsupported"))
        && advisory["status"] == "behind_latest"
        && advisory["latestVersion"].is_string()
}

/// `canOneClickUpdateProviderCandidate`: nothing runs yet, and one command updates them all.
fn updates_at_once(candidate: &ServerProvider, all: &[ServerProvider]) -> bool {
    let state = candidate.extra.get("updateState");
    let state = state.and_then(|state| state["status"].as_str());
    let mut alike = (all.iter())
        .filter(|provider| provider.driver == candidate.driver && is_behind(provider))
        .map(advisory);
    !matches!(state, Some("queued" | "running"))
        && alike.all(|other| {
            other["canUpdate"] == true
                && other["updateCommand"] == advisory(candidate)["updateCommand"]
        })
}

fn candidates(providers: &[ServerProvider]) -> Vec<Candidate> {
    let mut found: Vec<&ServerProvider> = Vec::new();
    for provider in providers.iter().filter(|provider| is_behind(provider)) {
        let is_default = |one: &ServerProvider| one.instance_id == one.driver;
        let known = found.iter_mut().find(|one| one.driver == provider.driver);
        match known {
            None => found.push(provider),
            Some(known) if is_default(known) && !is_default(provider) => {}
            Some(known) if is_default(provider) || provider.checked_at >= known.checked_at => {
                *known = provider;
            }
            Some(_) => {}
        }
    }
    found
        .into_iter()
        .filter(|candidate| updates_at_once(candidate, providers))
        .map(|candidate| Candidate {
            driver: candidate.driver.clone(),
            instance: candidate.instance_id.clone(),
            name: driver_label(&candidate.driver),
        })
        .collect()
}

fn is_managed(machine: &Machine) -> bool {
    machine.is_connected() && machine.may("providers:manage")
}

/// What can be updated now, by machine.
pub fn updatable(session: &Session) -> Vec<(ServerKey, Vec<Candidate>)> {
    let machines = session
        .machines
        .iter()
        .filter(|machine| is_managed(machine));
    machines
        .map(|machine| (machine.key, candidates(&machine.providers)))
        .filter(|(_, candidates)| !candidates.is_empty())
        .collect()
}

/// `ProviderUpdateRunOutcome`.
pub enum Outcome {
    Updated { driver: String },
    Interrupted,
    Failed(String),
}

/// How many providers were updated, wherever.
pub fn count_updated(outcomes: &[(ServerKey, Outcome)]) -> usize {
    let drivers: std::collections::HashSet<&str> = outcomes
        .iter()
        .filter_map(|(_, outcome)| match outcome {
            Outcome::Updated { driver } => Some(driver.as_str()),
            _ => None,
        })
        .collect();
    drivers.len()
}

pub async fn update(client: Client, label: String, candidate: Candidate) -> Outcome {
    let failed = |message: &str| {
        let name = &candidate.name;
        Outcome::Failed(format!("{label} · {name}: {message}"))
    };
    let payload = json!({ "provider": candidate.driver, "instanceId": candidate.instance });
    let updated = match client.call::<Value>("server.updateProvider", payload).await {
        Ok(updated) => updated,
        Err(CallError::Interrupted) => return Outcome::Interrupted,
        Err(error) => return failed(&error.to_string()),
    };
    let provider = updated["providers"]
        .as_array()
        .and_then(|all| (all.iter()).find(|one| one["instanceId"] == *candidate.instance));
    let state = provider.map_or(&Value::Null, |provider| &provider["updateState"]);
    if state["status"] == "succeeded" {
        let driver = candidate.driver;
        return Outcome::Updated { driver };
    }
    let message = state["message"].as_str();
    failed(message.unwrap_or_else(|| t("Provider update did not finish.")))
}

/// `useCheckProviderUpdates`: every machine forgets what it knew of newer versions and looks
/// again. `quiet`: what went wrong is not said.
pub fn check(session: &Entity<Session>, quiet: bool, cx: &mut App) -> Task<()> {
    let session = session.read(cx);
    let machines = session
        .machines
        .iter()
        .filter(|machine| is_managed(machine));
    let asked: Vec<_> = machines
        .filter_map(|machine| {
            let (client, label) = (machine.client()?.clone(), machine.saved.label.clone());
            Some(crate::bridge::spawn(async move {
                let payload = json!({ "refreshModels": true });
                match client
                    .call::<Value>("server.refreshProviders", payload)
                    .await
                {
                    Ok(_) | Err(CallError::Interrupted) => None,
                    Err(error) => Some(format!("{label}: {error}")),
                }
            }))
        })
        .collect();
    cx.spawn(async move |cx| {
        let failures: Vec<String> = join_all(asked)
            .await
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        if !quiet && !failures.is_empty() {
            let title = t("Could not check provider updates");
            let toast = Toast::new(Kind::Error, title).description(failures.join("\n"));
            cx.update(|cx| toast::show(toast, cx));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(instance: &str, driver: &str, extra: Value) -> ServerProvider {
        let mut provider = json!({
            "instanceId": instance,
            "driver": driver,
            "enabled": true,
            "installed": true,
            "version": "1.0.0",
            "status": "ready",
            "auth": { "status": "authenticated" },
            "checkedAt": "2026-12-01T00:00:00.000Z",
            "models": [],
        });
        for (name, value) in extra.as_object().into_iter().flatten() {
            provider[name] = value.clone();
        }
        serde_json::from_value(provider).expect("a provider")
    }

    #[test]
    fn a_driver_is_updated_once_and_only_when_one_command_does_it() {
        let behind = |command: &str| {
            json!({ "versionAdvisory": {
                "status": "behind_latest",
                "latestVersion": "1.1.0",
                "canUpdate": true,
                "updateCommand": command,
            }})
        };
        let work = provider("codex_work", "codex", behind("npm i"));
        let own = provider("codex", "codex", behind("npm i"));
        let found = candidates(&[work.clone(), own.clone()]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].instance, "codex");
        // Two installations need two commands.
        let other = provider("codex_work", "codex", behind("brew upgrade"));
        assert!(candidates(&[other, own]).is_empty());
        let mut running = behind("npm i");
        running["updateState"] = json!({ "status": "running" });
        assert!(candidates(&[provider("codex", "codex", running)]).is_empty());
        let mut broken = behind("npm i");
        broken["compatibilityAdvisory"] = json!({ "latestVersionStatus": "broken" });
        assert!(candidates(&[provider("codex", "codex", broken)]).is_empty());
    }
}
