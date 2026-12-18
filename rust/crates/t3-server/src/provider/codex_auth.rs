//! Sign-in for a Codex instance that uses the user's own Codex CLI login
//! (`apps/server/src/provider/CodexCliAuth.ts`). Each flow starts its own short-lived
//! `codex app-server` and drives `account/login/*`, so the CLI keeps owning auth.json.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::acp::{AcpClient, AcpError, Inbound, Spawn};
use super::auth_flow::{FlowCtx, SetupError};
use super::status::Status;

/// Codex's text when the OpenAI auth server refuses device-code sign-in.
const DEVICE_CODE_DISABLED: &str =
    r"(?i)device code login is not enabled|device code request failed with status 40[34]";
const DEVICE_CODE_DISABLED_DETAIL: &str = "ChatGPT refused device code sign-in. Turn on device code sign-in for Codex in ChatGPT security settings, or use an API key.";

pub(crate) fn methods() -> Vec<Value> {
    vec![
        json!({"id": "chatgpt", "name": "ChatGPT account", "description": null, "type": "agent"}),
        json!({"id": "apiKey", "name": "API key", "description": null, "type": "credentials"}),
    ]
}

pub(crate) struct CodexCliAuth {
    instance_id: String,
    launch: super::codex::Launch,
    home: Option<String>,
    server_cwd: PathBuf,
    status: Arc<Status>,
}

/// One short-lived `codex app-server`.
struct Client {
    client: Arc<AcpClient>,
    inbound: mpsc::UnboundedReceiver<Inbound>,
}

fn login_failure(message: Option<&str>) -> SetupError {
    let disabled = message.is_some_and(|message| {
        regex::Regex::new(DEVICE_CODE_DISABLED)
            .map(|re| re.is_match(message))
            .unwrap_or(false)
    });
    SetupError::new(
        "start",
        if disabled {
            DEVICE_CODE_DISABLED_DETAIL
        } else {
            "Codex could not finish ChatGPT sign-in. Start again."
        },
    )
}

impl CodexCliAuth {
    pub fn new(instance_id: &str, entry: &Value, status: Arc<Status>, server_cwd: PathBuf) -> Self {
        let config = &entry["config"];
        let mut launch = super::codex::launch(config);
        let instance_env = super::acp_flavor::instance_env(entry);
        let mut env = instance_env;
        env.append(&mut launch.env);
        launch.env = env;
        let home = launch
            .env
            .iter()
            .rev()
            .find(|(name, _)| name == "CODEX_HOME")
            .map(|(_, home)| home.clone());
        Self {
            instance_id: instance_id.to_owned(),
            launch,
            home,
            server_cwd,
            status,
        }
    }

    /// Instances that share a Codex home share one sign-in.
    pub fn credential_key(&self) -> String {
        let home = self.home.clone().unwrap_or_else(|| {
            std::env::var("CODEX_HOME")
                .ok()
                .filter(|home| !home.trim().is_empty())
                .unwrap_or_else(|| format!("{}/.codex", std::env::var("HOME").unwrap_or_default()))
        });
        format!("codex:{home}")
    }

    async fn on_changed(&self) {
        self.status.refresh_only(Some(&self.instance_id)).await;
    }

    async fn open(&self, operation: &str) -> Result<Client, SetupError> {
        let spawned = AcpClient::spawn_with(&Spawn {
            command: &self.launch.binary,
            args: &self.launch.args,
            cwd: &self.server_cwd,
            env: self.launch.env.clone(),
            env_remove: Vec::new(),
            jsonrpc_member: false,
            log_label: "codex app-server",
        });
        let (client, inbound) = spawned.map_err(|error| match error {
            AcpError::Spawn(_) => SetupError::new(
                operation,
                "Codex is not installed. Install Codex, then sign in.",
            ),
            _ => SetupError::new(operation, "Could not start Codex. Try again."),
        })?;
        let initialized = async {
            client
                .request("initialize", super::codex::initialize_params(false))
                .await?;
            client.notify("initialized", Value::Null).await
        };
        if initialized.await.is_err() {
            client.shutdown(Duration::from_secs(3)).await;
            return Err(SetupError::new(
                operation,
                "Could not start Codex. Try again.",
            ));
        }
        Ok(Client { client, inbound })
    }

    async fn confirm(&self, client: &Client, ctx: &FlowCtx) -> Result<(), SetupError> {
        ctx.verifying();
        let read = client
            .client
            .request("account/read", json!({"refreshToken": false}))
            .await
            .map_err(|_| {
                SetupError::new("verify", "Codex could not confirm the sign-in. Try again.")
            })?;
        if read["account"].is_null() {
            return Err(SetupError::new(
                "verify",
                "Codex did not report a signed-in account. Start again.",
            ));
        }
        self.on_changed().await;
        Ok(())
    }

    pub async fn authenticate(&self, method_id: &str, ctx: FlowCtx) -> Result<(), SetupError> {
        let mut client = self.open("start").await?;
        // The app-server stops when the flow ends, after its other finalizers.
        let closing = client.client.clone();
        ctx.add_finalizer(async move { closing.shutdown(Duration::from_secs(3)).await });
        if method_id == "apiKey" {
            return self.api_key(&mut client, &ctx).await;
        }
        self.chatgpt(&mut client, &ctx).await
    }

    async fn chatgpt(&self, client: &mut Client, ctx: &FlowCtx) -> Result<(), SetupError> {
        // Only a client on this machine (server mode) can reach the CLI's localhost callback.
        let kind = if ctx.callback_mode.as_deref() == Some("server") {
            "chatgpt"
        } else {
            "chatgptDeviceCode"
        };
        let started = client
            .client
            .request("account/login/start", json!({"type": kind}))
            .await
            .map_err(|error| match error {
                AcpError::Rpc { message, .. } => login_failure(Some(&message)),
                _ => login_failure(None),
            })?;
        let started_type = started["type"].as_str().unwrap_or_default();
        if started_type != "chatgpt" && started_type != "chatgptDeviceCode" {
            return Err(SetupError::new(
                "start",
                "Codex returned an unexpected sign-in response.",
            ));
        }
        let login_id = started["loginId"].clone();
        let pending = Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let pending = pending.clone();
            let cancel = client.client.clone();
            let login_id = login_id.clone();
            ctx.add_finalizer(async move {
                if pending.load(std::sync::atomic::Ordering::SeqCst) {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        cancel.request("account/login/cancel", json!({"loginId": login_id})),
                    )
                    .await;
                }
            });
        }
        let url = if started_type == "chatgpt" {
            started["authUrl"].as_str()
        } else {
            started["verificationUrl"].as_str()
        }
        .unwrap_or_default()
        .to_owned();
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err(SetupError::new(
                "start",
                "Codex returned an invalid sign-in link.",
            ));
        }
        if started_type == "chatgpt" {
            ctx.set_interaction(
                json!({"type": "browser", "id": "browser", "url": url, "requiresConsent": false,
                    "acceptsCallback": false}),
                None,
                None,
            );
        } else {
            let user_code = started["userCode"].as_str().unwrap_or_default().trim();
            if user_code.is_empty() || user_code.encode_utf16().count() > 256 {
                return Err(SetupError::new(
                    "start",
                    "Codex returned an invalid device code.",
                ));
            }
            ctx.set_interaction(
                json!({"type": "deviceCode", "id": "deviceCode", "url": url,
                    "userCode": user_code}),
                None,
                None,
            );
        }
        let completed = loop {
            match client.inbound.recv().await {
                Some(Inbound::Notification { method, params })
                    if method == "account/login/completed" && params["loginId"] == login_id =>
                {
                    break params;
                }
                Some(Inbound::Exited) | None => {
                    return Err(SetupError::new(
                        "start",
                        "Codex stopped before sign-in finished. Start again.",
                    ));
                }
                Some(_) => {}
            }
        };
        pending.store(false, std::sync::atomic::Ordering::SeqCst);
        if completed["success"] != true {
            return Err(login_failure(completed["error"].as_str()));
        }
        self.confirm(client, ctx).await
    }

    async fn api_key(&self, client: &mut Client, ctx: &FlowCtx) -> Result<(), SetupError> {
        let (tx, rx) = oneshot::channel::<String>();
        let tx = std::sync::Mutex::new(Some(tx));
        ctx.set_interaction(
            json!({"type": "credentials", "id": "apiKey",
                "fields": [{"name": "apiKey", "label": "OpenAI API key", "secret": true}]}),
            Some(Arc::new(move |response: &Value| {
                if response["type"] != "credentials" {
                    return Ok(());
                }
                let key = response["values"]["apiKey"]
                    .as_str()
                    .map(str::trim)
                    .unwrap_or_default();
                if key.is_empty() {
                    return Err(SetupError::new("respond", "Enter an OpenAI API key."));
                }
                if let Some(tx) = super::lock(&tx).take() {
                    let _ = tx.send(key.to_owned());
                }
                Ok(())
            })),
            None,
        );
        let stopped = async {
            loop {
                match client.inbound.recv().await {
                    Some(Inbound::Exited) | None => break,
                    Some(_) => {}
                }
            }
        };
        let api_key = tokio::select! {
            key = rx => key.ok(),
            () = stopped => None,
        };
        let Some(api_key) = api_key else {
            return Err(SetupError::new(
                "start",
                "Codex stopped before sign-in finished. Start again.",
            ));
        };
        // The key is in the request payload, so no Codex error is kept on this failure.
        client
            .client
            .request(
                "account/login/start",
                json!({"type": "apiKey", "apiKey": api_key}),
            )
            .await
            .map_err(|_| SetupError::new("start", "Codex did not accept the API key."))?;
        self.confirm(client, ctx).await
    }

    pub async fn logout(&self) -> Result<String, SetupError> {
        let run = async {
            let client = self.open("logout").await?;
            let result = client.client.request("account/logout", Value::Null).await;
            client.client.shutdown(Duration::from_secs(3)).await;
            result.map_err(|error| {
                let failed = SetupError::new("logout", "Codex could not sign out. Try again.");
                match error {
                    AcpError::Rpc {
                        code,
                        message,
                        data,
                    } => {
                        let mut cause = super::auth_flow::acp_request_cause(code, &message, &data);
                        cause["name"] = json!("CodexAppServerRequestError");
                        failed.with_cause(cause)
                    }
                    _ => failed,
                }
            })?;
            Ok::<_, SetupError>(())
        };
        match tokio::time::timeout(Duration::from_secs(30), run).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(SetupError::new(
                    "logout",
                    "Codex did not finish signing out in time.",
                ));
            }
        }
        self.on_changed().await;
        Ok("Signed out of Codex.".into())
    }
}
