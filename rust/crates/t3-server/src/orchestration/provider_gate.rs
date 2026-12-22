//! Which providers a command may start: `ThreadManagementService.assertProviderInstanceEnabled`
//! for the command's project, and the adapter lookup (`ProviderAdapterRegistry.get`), which
//! misses drivers this build lacks or the managed policy blocks.

use rusqlite::OptionalExtension;
use serde_json::{Map, Value};

use super::engine::{CommitError, Refusal};
use super::runtime::Orchestrator;
use super::sink::read_payload;
use super::str_field;
use crate::server_config::{project_instance_enabled, read_providers};

/// The start of every refusal for a provider without an adapter.
const NO_ADAPTER: &str = "No orchestration provider adapter is registered for ";

/// The provider instance `instance` names, unless no driver runs it.
pub fn adapter(settings: &Map<String, Value>, instance: &str) -> Result<Value, Refusal> {
    read_providers(std::path::Path::new("/nonexistent"), settings)
        .into_iter()
        .find(|provider| {
            str_field(provider, "instanceId") == Some(instance)
                && provider["availability"] != "unavailable"
        })
        .ok_or_else(|| Refusal(format!("{NO_ADAPTER}{instance}.")))
}

fn disabled(project: &str, instance: &str) -> Refusal {
    Refusal(format!(
        "Provider instance \"{instance}\" is disabled for project {project}."
    ))
}

/// Node's error behind a refusal from here, as the wire carries it.
pub fn refusal_cause(refusal: &str, command_id: &str) -> Option<Value> {
    if refusal.starts_with("Provider instance \"")
        && refusal.contains("\" is disabled for project ")
    {
        return Some(serde_json::json!({
            "name": "ThreadManagementProviderInstanceDisabledError",
            "message": refusal,
        }));
    }
    refusal.starts_with(NO_ADAPTER).then(|| {
        serde_json::json!({
            "name": "OrchestratorProviderAdapterError",
            "message": format!(
                "Provider adapter failed while dispatching orchestration command {command_id}."
            ),
            "cause": {"name": "ProviderAdapterRegistryLookupError", "message": refusal},
        })
    })
}

/// What a command would start: the thread or run its project and provider are read from.
struct Target<'a> {
    thread_id: &'a str,
    run_id: Option<&'a str>,
    instance: Option<&'a str>,
    /// Whether the command also needs the provider's adapter.
    starts: bool,
}

fn target(command: &Value) -> Option<Target<'_>> {
    let instance = str_field(&command["modelSelection"], "instanceId");
    let of_thread = |starts, instance| {
        Some(Target {
            thread_id: str_field(command, "threadId")?,
            run_id: None,
            instance,
            starts,
        })
    };
    match str_field(command, "type")? {
        "message.dispatch" => of_thread(true, instance),
        "thread.metadata.update" if !command["continuation"].is_null() => of_thread(false, None),
        "delegated_task.request" => Some(Target {
            thread_id: str_field(command, "parentThreadId")?,
            run_id: None,
            instance,
            starts: true,
        }),
        "prepared-run.release" | "prepared-run.retry" => Some(Target {
            run_id: Some(str_field(command, "runId")?),
            ..of_thread(false, None)?
        }),
        _ => None,
    }
}

impl Orchestrator {
    /// `assertDispatchTargetEnabled`. A command that already has a receipt replays it, and a
    /// thread that is missing is the command's own refusal.
    pub(super) async fn refuse_blocked_provider(&self, command: &Value) -> Result<(), CommitError> {
        let Some(target) = target(command) else {
            return Ok(());
        };
        let command_id = str_field(command, "commandId")
            .unwrap_or_default()
            .to_owned();
        let thread_id = target.thread_id.to_owned();
        let run_id = target.run_id.map(str::to_owned);
        let found = self
            .engine
            .read(move |connection| {
                if has_receipt(connection, &command_id)? {
                    return Ok(None);
                }
                let thread = read_payload(
                    connection,
                    "orchestration_v2_projection_threads",
                    "thread_id",
                    &thread_id,
                )?;
                let run = match run_id {
                    Some(id) => read_payload(
                        connection,
                        "orchestration_v2_projection_runs",
                        "run_id",
                        &id,
                    )?,
                    None => None,
                };
                Ok(Some((thread, run)))
            })
            .await?;
        let Some((Some(thread), run)) = found else {
            return Ok(());
        };
        let instance = match (target.run_id, &run) {
            (Some(_), Some(run)) => str_field(run, "providerInstanceId"),
            (Some(_), None) => return Ok(()),
            (None, _) => target
                .instance
                .or_else(|| str_field(&thread["modelSelection"], "instanceId")),
        };
        let Some(instance) = instance else {
            return Ok(());
        };
        let project = str_field(&thread, "projectId");
        self.refuse_provider(project, instance, target.starts)
    }

    /// `ThreadLaunchService`'s check of the provider a new thread starts on.
    pub(super) fn refuse_provider(
        &self,
        project: Option<&str>,
        instance: &str,
        starts: bool,
    ) -> Result<(), CommitError> {
        let settings = self.settings();
        if !project_instance_enabled(&settings, project, instance) {
            return Err(disabled(project.unwrap_or_default(), instance).into());
        }
        if starts {
            adapter(&settings, instance)?;
        }
        Ok(())
    }
}

pub(super) fn has_receipt(
    connection: &rusqlite::Connection,
    command_id: &str,
) -> rusqlite::Result<bool> {
    connection
        .query_row(
            "SELECT 1 FROM orchestration_command_receipts WHERE command_id = ?1",
            [command_id],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
}
