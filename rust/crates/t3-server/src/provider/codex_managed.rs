//! T3's own Codex on a ChatGPT connection (`setupMode: "managed"`): the runtime a sign-in and an
//! installed Codex make together (`CodexManagedRuntime.ts`) and its status check
//! (`Drivers/CodexManagedProvider.ts`, `CodexChatGptModels.ts`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::auth_flow::SetupError;
use super::chatgpt_auth::{ChatGptAuth, Credentials, NoAccess};
use super::chatgpt_broker::{COMMAND_TIMEOUT, TokenBroker};
use super::codex_installation::{CodexInstallation, Lease};
use super::{codex_home, status_codex};
use crate::config::ServerConfig;

const TOKEN_REFRESH_INTERVAL_MS: u32 = 30_000;
const CATALOG: &str = "https://api.openai.com/v1/models";
const CATALOG_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) fn is_managed(entry: &Value) -> bool {
    entry["config"]["setupMode"] == "managed"
}

pub(crate) struct ManagedCodex {
    config: ServerConfig,
    pub installation: Arc<CodexInstallation>,
    broker: TokenBroker,
}

/// A Codex that is ready to run on the connection.
pub(crate) struct Runtime {
    /// The instance's entry as Codex is launched with it.
    pub entry: Value,
    /// The profile the token command is bound to.
    revision: String,
    /// Keeps the executable in place.
    pub lease: Lease,
}

/// `managedCodexLaunchArgs`. Codex saves the provider's id with its threads and needs it
/// unchanged to resume them.
fn launch_args(command: &str, args: &[&str]) -> String {
    let provider = format!(
        r#"model_providers.openai_token_sharing={{name="OpenAI Token Sharing",base_url="https://api.openai.com/v1",model_catalog_url="{CATALOG}",wire_api="responses",requires_openai_auth=false,supports_websockets=false,auth={{command={},args={},timeout_ms={},refresh_interval_ms={TOKEN_REFRESH_INTERVAL_MS}}}}}"#,
        json!(command),
        json!(args),
        COMMAND_TIMEOUT.as_millis(),
    );
    let values = [
        r#"model_provider="openai_token_sharing""#,
        &provider,
        "features.api_key_model_discovery=true",
        "features.multi_agent=false",
        "features.multi_agent_v2=false",
        // Models that declare a multi-agent version still get agent tools without this.
        "agents.enabled=false",
    ];
    let args: Vec<String> = values.map(|value| format!("-c {}", json!(value))).into();
    args.join(" ")
}

impl ManagedCodex {
    pub fn new(config: &ServerConfig) -> Self {
        Self {
            installation: CodexInstallation::new(&config.base_dir),
            broker: TokenBroker::new(config.clone()),
            config: config.clone(),
        }
    }

    pub async fn shutdown(&self) {
        self.broker.shutdown().await;
    }

    fn auth(&self, instance_id: &str) -> Result<Arc<ChatGptAuth>, SetupError> {
        ChatGptAuth::of_instance(&self.config, instance_id)
            .map_err(|_| SetupError::new("access", "Could not read the saved ChatGPT connection."))
    }

    /// `makeCodexManagedRuntime.resolve`.
    async fn prepare(
        &self,
        auth: &Arc<ChatGptAuth>,
        instance_id: &str,
        entry: &Value,
    ) -> Result<Runtime, SetupError> {
        let failed = |operation, detail: &str| SetupError::new(operation, detail);
        // Before anything can use up a refresh token.
        let endpoint = self.broker.endpoint().await.ok_or_else(|| {
            failed(
                "runtime",
                "Could not prepare the private managed Codex token listener. Restart T3 and retry.",
            )
        })?;
        let lease =
            self.installation.acquire().await.map_err(|_| {
                failed("install", "Set up managed Codex before starting a session.")
            })?;
        let revision = auth.access(None).await?.profile_key();
        let home = codex_home::prepare_managed(&self.config.state_dir, instance_id, entry)
            .map_err(|detail| failed("runtime", &detail))?;
        std::fs::create_dir_all(&home)
            .map_err(|_| failed("runtime", "Could not prepare the managed Codex runtime."))?;
        let command = super::acp_flavor::self_command();
        let endpoint = endpoint.display().to_string();
        let args = [
            "__managed-chatgpt-token",
            &endpoint,
            instance_id,
            auth.environment_id(),
            &revision,
        ];
        let mut effective = entry.clone();
        effective["config"] = json!({"enabled": true, "setupMode": "managed",
            "binaryPath": lease.executable.path, "homePath": home,
            "launchArgs": launch_args(&command, &args)});
        Ok(Runtime {
            entry: effective,
            revision,
            lease,
        })
    }

    /// The runtime, unless the sign-in is changing.
    pub async fn resolve(&self, instance_id: &str, entry: &Value) -> Result<Runtime, NoAccess> {
        let auth = self.auth(instance_id).map_err(NoAccess::Refused)?;
        let runtime = self.prepare(&auth, instance_id, entry);
        let runtime = auth.shared.with_access(runtime).await?;
        runtime.map_err(NoAccess::Refused)
    }

    /// Runs `task` on the runtime for as long as the sign-in stays.
    pub async fn run<T>(
        &self,
        instance_id: &str,
        entry: &Value,
        task: impl AsyncFnOnce(&Value) -> T,
    ) -> Result<T, NoAccess> {
        let auth = self.auth(instance_id).map_err(NoAccess::Refused)?;
        let task = async {
            let runtime = self.prepare(&auth, instance_id, entry).await?;
            Ok(task(&runtime.entry).await)
        };
        let done = auth.shared.with_access(task).await?;
        done.map_err(NoAccess::Refused)
    }

    /// The instance's status, from its pending snapshot `base`; `None` when a sign-in change made
    /// the check worthless, as it brings another one.
    pub async fn check(
        &self,
        instance_id: &str,
        entry: &Value,
        mut base: Value,
        cwd: &Path,
    ) -> Option<Value> {
        let (shared, shadow) = codex_home::managed(&self.config.state_dir, instance_id, entry);
        base["runtimePaths"] = json!({"homePath": shared, "shadowHomePath": shadow});
        let Ok(executable) = self.installation.resolve().await else {
            base["message"] = json!("Set up Codex to get started.");
            base["auth"] = json!({"status": "unauthenticated"});
            return Some(base);
        };
        base["installed"] = json!(true);
        base["version"] = json!(executable.version);
        let auth = self.auth(instance_id).ok();
        let read = || auth.as_ref().and_then(|auth| auth.read().ok().flatten());
        let Some((auth, saved)) = auth.as_ref().zip(read()) else {
            base["message"] = json!("Sign in with ChatGPT to use Codex.");
            base["auth"] = json!({"status": "unauthenticated"});
            return Some(base);
        };
        if !saved.shares_tokens() {
            base["message"] = json!(
                "Signed in with ChatGPT, but token sharing is disabled. Sign in again and enable token sharing, or use another provider."
            );
            base["auth"] = account(&saved);
            return Some(base);
        }
        let usage = json!({"checkedAt": base["checkedAt"], "windows": [],
            "unavailable": {"reason": "unsupported", "message":
                "T3 Code cannot show limits for ChatGPT connections. View your usage in ChatGPT, or use a Codex CLI subscription login to see limits here."},
            "externalUsage": {"label": "ChatGPT usage",
                "url": "https://chatgpt.com/#settings/Usage"}});
        let checked = match self.resolve(instance_id, entry).await {
            Ok(runtime) => probe(auth, &saved, &runtime, cwd).await,
            Err(NoAccess::Refused(error)) => Err(error),
            Err(NoAccess::Stopped) => return None,
        };
        match checked {
            Ok(fields) => {
                base.as_object_mut()?.shift_remove("message");
                base.as_object_mut()?.extend(fields.as_object()?.clone());
                if base["version"].is_null() {
                    base["version"] = json!(executable.version);
                }
                base["auth"] = account(&saved);
                base["auth"]["type"] = json!("chatgpt");
                base["usageLimits"] = usage;
            }
            Err(_) => {
                base["message"] = json!(
                    "Could not check Codex right now. Retry, or reconnect in provider settings."
                );
                let current = read();
                if current.as_ref().is_some_and(Credentials::shares_tokens) {
                    base["usageLimits"] = usage;
                }
                base["auth"] = current.map_or_else(
                    || json!({"status": "unauthenticated", "label": "ChatGPT"}),
                    |current| account(&current),
                );
            }
        }
        Some(base)
    }
}

fn account(credentials: &Credentials) -> Value {
    let mut auth = json!({"status": "unauthenticated", "label": "ChatGPT"});
    if credentials.shares_tokens() {
        auth = json!({"subscriptionSharing": true, "profileId": credentials.client_id,
            "status": "authenticated", "label": "ChatGPT"});
    }
    if let Some(email) = credentials.email() {
        auth["email"] = json!(email);
    }
    auth
}

async fn probe(
    auth: &Arc<ChatGptAuth>,
    saved: &Credentials,
    runtime: &Runtime,
    cwd: &Path,
) -> Result<Value, SetupError> {
    let mut fields = status_codex::probe_managed(&runtime.entry, cwd).await;
    let credentials = auth.access(None).await?;
    // Another server can replace the saved profile meanwhile. Its token never goes out for the
    // models of this one.
    if credentials.profile_key() != runtime.revision || saved.profile_key() != runtime.revision {
        return Err(SetupError::new(
            "models",
            "The ChatGPT connection changed while checking Codex. Retry.",
        ));
    }
    let native = fields["models"].take();
    let models = tokio::time::timeout(CATALOG_TIMEOUT, catalog(&credentials.access_token)).await;
    let models = models
        .ok()
        .flatten()
        .ok_or_else(|| SetupError::new("models", "ChatGPT did not list its models."))?;
    let models = models
        .into_iter()
        .filter(|model| model.visibility == "list");
    fields["models"] = models
        .map(|model| model.with_native(native.as_array().map_or(&[], Vec::as_slice)))
        .collect();
    if let Some(commands) = fields["slashCommands"].as_array_mut() {
        commands.retain(|command| command["name"] != "feedback");
    }
    Ok(fields)
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    slug: String,
    display_name: String,
    visibility: String,
    default_reasoning_level: Option<String>,
    supported_reasoning_levels: Option<Vec<Level>>,
}

#[derive(Deserialize)]
struct Level {
    effort: String,
}

/// `chatGptModels`: what the account may use.
async fn catalog(token: &str) -> Option<Vec<Model>> {
    let request = super::chatgpt_auth::http().get(CATALOG).bearer_auth(token);
    let response = request.send().await.ok()?;
    if response.status().as_u16() != 200 {
        return None;
    }
    let body = response.bytes().await.ok()?;
    let catalog: Catalog = serde_json::from_slice(&body).ok()?;
    let is_empty = |model: &Model| {
        let mut levels = model.supported_reasoning_levels.iter().flatten();
        model.slug.is_empty()
            || model.display_name.is_empty()
            || model.default_reasoning_level.as_deref() == Some("")
            || levels.any(|level| level.effort.is_empty())
    };
    (!catalog.models.iter().any(is_empty)).then_some(catalog.models)
}

impl Model {
    /// The model as the installed Codex describes it. That Codex can be older than the model; the
    /// catalogue still lists its efforts.
    fn with_native(self, native: &[Value]) -> Value {
        let known = native.iter().find(|known| known["slug"] == *self.slug);
        let mut model = known.cloned().unwrap_or_else(|| json!({}));
        if model["capabilities"].is_null() {
            model["capabilities"] = match (
                &self.default_reasoning_level,
                &self.supported_reasoning_levels,
            ) {
                (Some(default), Some(levels)) => {
                    let efforts = levels
                        .iter()
                        .map(|level| json!({"reasoningEffort": level.effort}));
                    status_codex::model_capabilities(&json!({"model": self.slug,
                        "defaultReasoningEffort": default,
                        "supportedReasoningEfforts": efforts.collect::<Vec<_>>()}))
                }
                _ => Value::Null,
            };
        }
        // ChatGPT's connections refuse service tiers.
        if let Some(Value::Array(options)) = model.pointer_mut("/capabilities/optionDescriptors") {
            options.retain(|option| option["id"] != "serviceTier");
        }
        model["slug"] = json!(self.slug);
        model["name"] = json!(self.display_name);
        model["isCustom"] = json!(false);
        model
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_gets_the_token_command_as_one_argument() {
        let args = launch_args(
            "/opt/T3 \"Code\"/t3",
            &["__managed-chatgpt-token", "/tmp/a b/s"],
        );
        let args = super::super::pi_launch::tokenize_cli_args(&args);
        assert_eq!(args.len(), 12);
        assert_eq!(args[1], r#"model_provider="openai_token_sharing""#);
        assert!(args[3].contains(
            r#"auth={command="/opt/T3 \"Code\"/t3",args=["__managed-chatgpt-token","/tmp/a b/s"],timeout_ms=80000"#
        ), "{}", args[3]);
    }
}
