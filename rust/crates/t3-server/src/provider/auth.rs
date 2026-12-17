//! `provider.auth.*` (`apps/server/src/provider/ProviderAuthService.ts`): each instance's sign-in
//! controller, built from its settings entry and rebuilt when that entry changes, with the
//! service rules around it (one credential change at a time, shared sign-ins, stopping the
//! sessions that use the credentials being changed).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::auth_flow::{AuthFlow, FlowCtx, SetupError, StopSessions};
use super::{Providers, lock};

/// A driver's sign-in.
pub(crate) enum Backend {
    Claude(super::claude_auth::ClaudeAuth),
    CodexCli(super::codex_auth::CodexCliAuth),
    Registry(super::registry_auth::RegistryAuth),
}

impl Backend {
    pub fn static_methods(&self) -> Option<Vec<Value>> {
        match self {
            Self::Claude(_) => Some(super::claude_auth::methods()),
            Self::CodexCli(_) => Some(super::codex_auth::methods()),
            Self::Registry(_) => None,
        }
    }

    pub async fn methods(&self) -> Result<Vec<Value>, SetupError> {
        match self {
            Self::Registry(auth) => auth.methods().await,
            _ => Ok(self.static_methods().unwrap_or_default()),
        }
    }

    pub fn default_method(&self) -> Option<String> {
        match self {
            Self::Claude(_) => Some("claudeai".into()),
            Self::CodexCli(_) => Some("chatgpt".into()),
            Self::Registry(auth) => auth.default_method(),
        }
    }

    pub fn refresh_methods_after_auth(&self) -> bool {
        false
    }

    pub fn supports_remove_method(&self) -> bool {
        false
    }

    pub async fn remove_method(&self, _method_id: &str) -> Result<(), SetupError> {
        Ok(())
    }

    pub fn describe_failure(&self, error: &SetupError) -> String {
        match self {
            Self::Registry(_) => super::registry_auth::describe_failure(error),
            _ => error.detail.clone(),
        }
    }

    pub async fn authenticate(&self, method_id: &str, ctx: FlowCtx) -> Result<(), SetupError> {
        match self {
            Self::Claude(auth) => auth.authenticate(method_id, ctx).await,
            Self::CodexCli(auth) => auth.authenticate(method_id, ctx).await,
            Self::Registry(auth) => auth.authenticate(method_id, ctx).await,
        }
    }

    pub async fn logout(&self) -> Result<Option<String>, SetupError> {
        match self {
            Self::Claude(auth) => auth.logout().await.map(Some),
            Self::CodexCli(auth) => auth.logout().await.map(Some),
            Self::Registry(auth) => auth.logout().await.map(|()| None),
        }
    }
}

/// The controllers by instance, with the settings entry each was built from.
#[derive(Default)]
pub(crate) struct AuthControllers {
    by_instance: Mutex<HashMap<String, (Value, Arc<AuthFlow>)>>,
    /// `credentialChanges`: one sign-in start, sign-out or method removal at a time.
    credential_changes: tokio::sync::Mutex<()>,
}

enum Lookup {
    Missing,
    Unsupported,
    /// Supported by Node, not by this server yet.
    NotPorted,
    Controller(Arc<AuthFlow>),
}

fn instance_entry(providers: &Providers, instance_id: &str) -> Option<(String, Value)> {
    super::setup::instance(providers, instance_id)
}

fn lookup(providers: &Providers, instance_id: &str) -> Lookup {
    let Some((driver, entry)) = instance_entry(providers, instance_id) else {
        return Lookup::Missing;
    };
    let fingerprint = serde_json::json!({"driver": driver, "entry": entry});
    let controllers = &providers.auth;
    if let Some((built, flow)) = lock(&controllers.by_instance).get(instance_id)
        && *built == fingerprint
    {
        return Lookup::Controller(flow.clone());
    }
    let status = providers.status.clone();
    let config = &entry["config"];
    let built = match driver.as_str() {
        "claudeAgent" => {
            let auth = super::claude_auth::ClaudeAuth::new(instance_id, &entry, status);
            let key = auth.credential_key();
            AuthFlow::new(instance_id, ("provider", key), Backend::Claude(auth))
        }
        "codex" if config["setupMode"] != "managed" => {
            let auth = super::codex_auth::CodexCliAuth::new(
                instance_id,
                &entry,
                status,
                providers.engine().config.cwd.clone(),
            );
            let key = auth.credential_key();
            AuthFlow::new(instance_id, ("provider", key), Backend::CodexCli(auth))
        }
        "acpRegistry" if config["source"] == "local" => {
            let auth = super::registry_auth::RegistryAuth::new(
                instance_id,
                &entry,
                providers.engine().config.cwd.clone(),
                status,
            );
            let key = auth.credential_key();
            AuthFlow::new(instance_id, ("provider", key), Backend::Registry(auth))
        }
        "codex" | "cursor" | "antigravity" | "acpRegistry" => return Lookup::NotPorted,
        _ => return Lookup::Unsupported,
    };
    let previous =
        lock(&controllers.by_instance).insert(instance_id.to_owned(), (fingerprint, built.clone()));
    if let Some((_, previous)) = previous {
        previous.close();
    }
    Lookup::Controller(built)
}

/// Builds every instance's sign-in controller, as Node's registry does at startup: an ACP agent's
/// methods are discovered right away.
pub(crate) fn warm(providers: &Arc<Providers>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let settings = crate::server_config::read_settings(&providers.engine().config.settings_path());
    let ids: Vec<String> = settings
        .get("providerInstances")
        .and_then(Value::as_object)
        .map(|instances| instances.keys().cloned().collect())
        .unwrap_or_default();
    for id in ids {
        let _ = lookup(providers, &id);
    }
}

/// `getController`.
fn controller(
    providers: &Providers,
    instance_id: &str,
    operation: &str,
) -> Result<Arc<AuthFlow>, SetupError> {
    match lookup(providers, instance_id) {
        Lookup::Controller(flow) => Ok(flow),
        Lookup::Missing => Err(SetupError::new(
            operation,
            "This provider instance is no longer available.",
        )),
        Lookup::Unsupported => Err(SetupError::new(
            operation,
            "This provider does not support sign-in in T3 Code.",
        )),
        Lookup::NotPorted => Err(SetupError::new(
            operation,
            "This server cannot run this provider setup step yet.",
        )),
    }
}

/// The other built controllers that share `flow`'s sign-in.
fn sharing(providers: &Providers, flow: &AuthFlow) -> Vec<Arc<AuthFlow>> {
    lock(&providers.auth.by_instance)
        .values()
        .filter(|(_, other)| other.instance_id != flow.instance_id && other.binding == flow.binding)
        .map(|(_, other)| other.clone())
        .collect()
}

/// `checkSharedBinding`.
fn check_shared_binding(
    providers: &Providers,
    flow: &AuthFlow,
    operation: &str,
) -> Result<(), SetupError> {
    if sharing(providers, flow)
        .iter()
        .any(|other| other.is_changing())
    {
        return Err(SetupError::new(
            operation,
            "Another provider instance is changing this shared sign-in. Finish or cancel it first.",
        ));
    }
    Ok(())
}

/// `stopSessions`: every live session of the instance, and of instances sharing its sign-in,
/// stops; those instances' sign-in states reset.
fn stop_sessions(providers: &Arc<Providers>, flow: &Arc<AuthFlow>) -> StopSessions {
    let providers = providers.clone();
    let flow = flow.clone();
    Box::pin(async move {
        let others = sharing(&providers, &flow);
        providers.close_instance_sessions(&flow.instance_id).await;
        for other in &others {
            providers.close_instance_sessions(&other.instance_id).await;
        }
        for other in others {
            other.invalidate();
        }
        Ok(())
    })
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str)
}

/// The unary `provider.auth.*` requests; `owner` is the client's session id.
pub(crate) async fn handle(
    providers: &Arc<Providers>,
    tag: &str,
    input: &Value,
    owner: &str,
) -> Result<Value, Value> {
    let instance_id = text(input, "instanceId").unwrap_or_default();
    let wire = |error: SetupError| error.wire(instance_id);
    let flow_id = text(input, "flowId").unwrap_or_default();
    match tag {
        "provider.auth.start" => {
            let _changing = providers.auth.credential_changes.lock().await;
            let flow = controller(providers, instance_id, "start").map_err(wire)?;
            check_shared_binding(providers, &flow, "start").map_err(wire)?;
            flow.start(
                owner,
                stop_sessions(providers, &flow),
                text(input, "methodId").map(str::to_owned),
                text(input, "callbackMode").map(str::to_owned),
            )
            .map_err(wire)
        }
        "provider.auth.respond" => {
            let flow = controller(providers, instance_id, "respond").map_err(wire)?;
            flow.respond(
                owner,
                flow_id,
                text(input, "interactionId").unwrap_or_default(),
                &input["response"],
            )
            .map_err(wire)
        }
        "provider.auth.complete" => {
            let flow = controller(providers, instance_id, "complete").map_err(wire)?;
            flow.complete(
                owner,
                flow_id,
                text(input, "callbackUrl").unwrap_or_default(),
            )
            .map_err(wire)
        }
        "provider.auth.cancel" => {
            let flow = controller(providers, instance_id, "cancel").map_err(wire)?;
            flow.cancel(owner, flow_id).await.map_err(wire)
        }
        "provider.auth.removeMethod" => {
            let _changing = providers.auth.credential_changes.lock().await;
            let flow = controller(providers, instance_id, "removeMethod").map_err(wire)?;
            check_shared_binding(providers, &flow, "removeMethod").map_err(wire)?;
            if !flow.supports_remove_method() {
                return Err(wire(SetupError::new(
                    "removeMethod",
                    "This provider does not support removing saved sign-in methods.",
                )));
            }
            flow.remove_method(text(input, "methodId").unwrap_or_default())
                .await
                .map_err(wire)
        }
        _ => logout(providers, instance_id).await.map_err(wire),
    }
}

/// `provider.auth.logout`.
pub(crate) async fn logout(
    providers: &Arc<Providers>,
    instance_id: &str,
) -> Result<Value, SetupError> {
    let _changing = providers.auth.credential_changes.lock().await;
    let flow = controller(providers, instance_id, "logout")?;
    check_shared_binding(providers, &flow, "logout")?;
    flow.logout(stop_sessions(providers, &flow)).await
}

/// `provider.auth.subscribe`.
pub(crate) fn subscribe(
    providers: &Arc<Providers>,
    input: &Value,
    owner: &str,
) -> Result<tokio::sync::mpsc::Receiver<Vec<Value>>, Value> {
    let instance_id = text(input, "instanceId").unwrap_or_default();
    let flow = controller(providers, instance_id, "subscribe").map_err(|e| e.wire(instance_id))?;
    Ok(flow.subscribe(owner))
}
