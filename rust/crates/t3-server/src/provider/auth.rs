//! `provider.auth.*` (`apps/server/src/provider/ProviderAuthService.ts`): each instance's sign-in
//! controller, built from its settings entry and rebuilt when that entry changes, with the
//! service rules around it (one credential change at a time, shared sign-ins, stopping the
//! sessions that use the credentials being changed).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::auth_flow::{AuthFlow, FlowCtx, SetupError, StopSessions};
use super::chatgpt_auth::ChatGptAuth;
use super::{Providers, lock};
use crate::orchestration::str_field;

/// A driver's sign-in.
pub(crate) enum Backend {
    Claude(super::claude_auth::ClaudeAuth),
    CodexCli(super::codex_auth::CodexCliAuth),
    Registry(super::registry_auth::RegistryAuth),
    ChatGpt(Arc<ChatGptAuth>),
}

impl Backend {
    pub fn static_methods(&self) -> Option<Vec<Value>> {
        match self {
            Self::Claude(_) => Some(super::claude_auth::methods()),
            Self::CodexCli(_) => Some(super::codex_auth::methods()),
            Self::Registry(_) | Self::ChatGpt(_) => None,
        }
    }

    /// What the sessions on this sign-in go by.
    pub fn shared(&self) -> Option<&Arc<super::chatgpt_auth::Shared>> {
        match self {
            Self::ChatGpt(auth) => Some(&auth.shared),
            _ => None,
        }
    }

    pub async fn methods(&self) -> Result<Vec<Value>, SetupError> {
        match self {
            Self::Registry(auth) => auth.methods().await,
            Self::ChatGpt(auth) => auth.methods(),
            _ => Ok(self.static_methods().unwrap_or_default()),
        }
    }

    pub fn default_method(&self) -> Option<String> {
        match self {
            Self::Claude(_) => Some("claudeai".into()),
            Self::CodexCli(_) => Some("chatgpt".into()),
            Self::Registry(auth) => auth.default_method(),
            Self::ChatGpt(_) => None,
        }
    }

    pub fn refresh_methods_after_auth(&self) -> bool {
        matches!(self, Self::ChatGpt(_))
    }

    pub fn supports_remove_method(&self) -> bool {
        matches!(self, Self::ChatGpt(_))
    }

    pub async fn remove_method(&self, method_id: &str) -> Result<(), SetupError> {
        match self {
            Self::ChatGpt(auth) => auth.remove_method(method_id).await,
            _ => Ok(()),
        }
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
            Self::ChatGpt(auth) => auth.authenticate(method_id, ctx).await,
        }
    }

    pub async fn logout(&self) -> Result<Option<String>, SetupError> {
        match self {
            Self::Claude(auth) => auth.logout().await.map(Some),
            Self::CodexCli(auth) => auth.logout().await.map(Some),
            Self::Registry(auth) => auth.logout().await.map(|()| None),
            Self::ChatGpt(auth) => auth.logout().await,
        }
    }
}

/// An instance's sign-in controller: the shared state machine with a driver backend, or Grok
/// Build's (`makeCursorAuth`) or Antigravity's (`makeAntigravityAuth`) own.
#[derive(Clone)]
pub(crate) enum Controller {
    Flow(Arc<AuthFlow>),
    Cursor(Arc<super::cursor_auth::CursorAuth>),
    Antigravity(Arc<super::antigravity::Instance>),
}

impl Controller {
    fn instance_id(&self) -> &str {
        match self {
            Self::Flow(flow) => &flow.instance_id,
            Self::Cursor(auth) => &auth.instance_id,
            Self::Antigravity(instance) => &instance.sign_in.instance_id,
        }
    }

    fn binding(&self) -> &(&'static str, String) {
        match self {
            Self::Flow(flow) => &flow.binding,
            Self::Cursor(auth) => &auth.binding,
            Self::Antigravity(instance) => &instance.sign_in.binding,
        }
    }

    pub(crate) fn is_changing(&self) -> bool {
        match self {
            Self::Flow(flow) => flow.is_changing(),
            Self::Cursor(auth) => auth.is_changing(),
            Self::Antigravity(instance) => instance.sign_in.is_changing(),
        }
    }

    fn invalidate(&self) {
        if let Self::Flow(flow) = self {
            flow.invalidate();
        }
    }

    fn close(&self) {
        match self {
            Self::Flow(flow) => flow.close(),
            Self::Cursor(auth) => auth.close(),
            Self::Antigravity(instance) => instance.sign_in.close(),
        }
    }
}

/// The controllers by instance, with the settings entry each was built from.
#[derive(Default)]
pub(crate) struct AuthControllers {
    by_instance: Mutex<HashMap<String, (Value, Controller)>>,
    /// `credentialChanges`: one sign-in start, sign-out or method removal at a time.
    credential_changes: tokio::sync::Mutex<()>,
}

enum Lookup {
    Missing,
    Unsupported,
    /// The server's own folder cannot be read.
    NoStorage,
    Controller(Controller),
}

fn instance_entry(providers: &Providers, instance_id: &str) -> Option<(String, Value)> {
    super::setup::instance(providers, instance_id)
}

fn lookup(providers: &Providers, instance_id: &str) -> Lookup {
    let Some((driver, entry)) = instance_entry(providers, instance_id) else {
        return Lookup::Missing;
    };
    let fingerprint = serde_json::json!({"driver": driver,
        "entry": super::reconfigure::runtime_entry(&entry)});
    let controllers = &providers.auth;
    if let Some((built, flow)) = lock(&controllers.by_instance).get(instance_id)
        && *built == fingerprint
    {
        return Lookup::Controller(flow.clone());
    }
    let status = providers.status.clone();
    let config = &entry["config"];
    let built = match driver.as_str() {
        "cursor" => Controller::Cursor(super::cursor_auth::CursorAuth::new(
            instance_id,
            &entry,
            &providers.engine().config.state_dir,
            status,
        )),
        "claudeAgent" => {
            let auth = super::claude_auth::ClaudeAuth::new(instance_id, &entry, status);
            let key = auth.credential_key();
            Controller::Flow(AuthFlow::new(
                instance_id,
                ("provider", key),
                Backend::Claude(auth),
            ))
        }
        "codex" if config["setupMode"] != "managed" => {
            let auth = super::codex_auth::CodexCliAuth::new(
                instance_id,
                &entry,
                status,
                providers.engine().config.cwd.clone(),
            );
            let key = auth.credential_key();
            Controller::Flow(AuthFlow::new(
                instance_id,
                ("provider", key),
                Backend::CodexCli(auth),
            ))
        }
        "acpRegistry" => {
            let auth = super::registry_auth::RegistryAuth::new(
                instance_id,
                &entry,
                providers.engine().config.clone(),
                status,
            );
            let key = auth.credential_key();
            Controller::Flow(AuthFlow::new(
                instance_id,
                ("provider", key),
                Backend::Registry(auth),
            ))
        }
        "codex" => {
            let config = &providers.engine().config;
            let Ok(auth) = ChatGptAuth::of_instance(config, instance_id) else {
                return Lookup::NoStorage;
            };
            let binding = ("t3", auth.key.clone());
            let flow = AuthFlow::new(instance_id, binding, Backend::ChatGpt(auth));
            follow_sign_in(providers, &flow);
            Controller::Flow(flow)
        }
        "antigravity" => match status.antigravity(instance_id) {
            Some(instance) => Controller::Antigravity(instance),
            None => return Lookup::Missing,
        },
        _ => return Lookup::Unsupported,
    };
    let previous =
        lock(&controllers.by_instance).insert(instance_id.to_owned(), (fingerprint, built.clone()));
    if let Some((_, previous)) = previous {
        previous.close();
    }
    Lookup::Controller(built)
}

/// Where a finished sign-in leads when the client named no page of its own.
fn return_page(providers: &Providers) -> Option<String> {
    let config = &providers.engine().config;
    let origin = match &config.dev_url {
        Some(url) => url.clone(),
        None => config.origin(url::Url::parse(providers.mcp.endpoint()?).ok()?.port()?),
    };
    let page = url::Url::parse(&origin).ok()?.join("/welcome").ok()?;
    Some(page.into())
}

/// Checks a managed Codex again whenever its sign-in comes to rest.
fn follow_sign_in(providers: &Providers, flow: &Arc<AuthFlow>) {
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};
    let mut changes = flow.changes();
    let status = Arc::downgrade(&providers.status);
    let instance_id = flow.instance_id.clone();
    tokio::spawn(async move {
        loop {
            let mut settled = false;
            let mut change = changes.recv().await.map_err(|error| match error {
                RecvError::Closed => TryRecvError::Closed,
                RecvError::Lagged(missed) => TryRecvError::Lagged(missed),
            });
            loop {
                match change {
                    Ok((_, state)) => {
                        settled = matches!(
                            state["phase"].as_str(),
                            Some("idle" | "succeeded" | "failed" | "cancelled")
                        );
                    }
                    Err(TryRecvError::Closed) => return,
                    Err(TryRecvError::Lagged(_)) => {}
                    Err(TryRecvError::Empty) => break,
                }
                change = changes.try_recv();
            }
            if settled {
                let Some(status) = status.upgrade() else {
                    return;
                };
                status.refresh_only(Some(&instance_id)).await;
            }
        }
    });
}

/// A reconfigured instance's sign-in controller is closed (ending its flow) and, while the
/// instance remains, rebuilt.
pub(crate) fn rebuild(providers: &Arc<Providers>, instance_id: &str) {
    if let Lookup::Missing = lookup(providers, instance_id)
        && let Some((_, previous)) = lock(&providers.auth.by_instance).remove(instance_id)
    {
        previous.close();
    }
}

/// Builds every instance's sign-in controller, as Node's registry does at startup: an ACP agent's
/// methods are discovered right away.
pub(super) fn warm(providers: &Arc<Providers>) {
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

/// `ProviderRegistry.refreshInstance` (of every instance for `None`): an ACP agent's sign-in
/// methods are read again with its status.
pub(super) async fn refresh(providers: &Arc<Providers>, only: Option<&str>) -> Vec<Value> {
    let statuses = providers.status.refresh_only(only).await;
    let methods = statuses
        .iter()
        .filter(|status| status["driver"] == "acpRegistry" && status["enabled"] == true)
        .filter_map(|status| str_field(status, "instanceId"))
        .filter(|id| only.is_none_or(|only| only == *id))
        .filter_map(|id| match lookup(providers, id) {
            Lookup::Controller(Controller::Flow(flow)) => Some(flow),
            _ => None,
        })
        .map(|flow| async move { flow.refresh_methods().await });
    futures_util::future::join_all(methods).await;
    statuses
}

/// `getController`.
fn controller(
    providers: &Providers,
    instance_id: &str,
    operation: &str,
) -> Result<Controller, SetupError> {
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
        Lookup::NoStorage => Err(SetupError::new(
            operation,
            "Could not read the saved ChatGPT connection.",
        )),
    }
}

/// The other built controllers that share `flow`'s sign-in.
fn sharing(providers: &Providers, flow: &Controller) -> Vec<Controller> {
    lock(&providers.auth.by_instance)
        .values()
        .filter(|(_, other)| {
            other.instance_id() != flow.instance_id() && other.binding() == flow.binding()
        })
        .map(|(_, other)| other.clone())
        .collect()
}

/// Whether the instance's sign-in is changing (`withAccess` admission).
pub(crate) fn is_changing(providers: &Providers, instance_id: &str) -> bool {
    lock(&providers.auth.by_instance)
        .get(instance_id)
        .is_some_and(|(_, controller)| controller.is_changing())
}

/// `checkSharedBinding`.
fn check_shared_binding(
    providers: &Providers,
    flow: &Controller,
    operation: &str,
) -> Result<(), SetupError> {
    if sharing(providers, flow).iter().any(Controller::is_changing) {
        return Err(SetupError::new(
            operation,
            "Another provider instance is changing this shared sign-in. Finish or cancel it first.",
        ));
    }
    Ok(())
}

/// `stopSessions`: every live session of the instance, and of instances sharing its sign-in,
/// stops; those instances' sign-in states reset.
fn stop_sessions(providers: &Arc<Providers>, flow: &Controller) -> StopSessions {
    let providers = providers.clone();
    let flow = flow.clone();
    Box::pin(async move {
        let others = sharing(&providers, &flow);
        providers.close_instance_sessions(flow.instance_id()).await;
        for other in &others {
            providers.close_instance_sessions(other.instance_id()).await;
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

/// The id OpenAI gives an app it registered.
pub(crate) fn is_client_id(id: &Value) -> bool {
    let own = id.as_str().and_then(|id| id.strip_prefix("oaiapp_"));
    own.is_some_and(|own| {
        let is_word = |byte: u8| byte.is_ascii_alphanumeric() || b"_-".contains(&byte);
        !own.is_empty() && own.bytes().all(is_word)
    })
}

const NO_TRANSFER: &str = "This provider does not support ChatGPT profile transfer.";

fn chatgpt(
    flow: &Controller,
    operation: &str,
) -> Result<(Arc<AuthFlow>, Arc<ChatGptAuth>), SetupError> {
    match flow {
        Controller::Flow(flow) => match flow.backend() {
            Backend::ChatGpt(auth) => Some((flow.clone(), auth.clone())),
            _ => None,
        },
        Controller::Cursor(_) | Controller::Antigravity(_) => None,
    }
    .ok_or_else(|| SetupError::new(operation, NO_TRANSFER))
}

/// `provider.chatgpt.reconnect-profile`: what another server needs to sign the same account in.
pub(crate) fn reconnect_profile(providers: &Providers, input: &Value) -> Result<Value, Value> {
    let instance_id = text(input, "instanceId").unwrap_or_default();
    let read = || {
        let (_, auth) = chatgpt(&controller(providers, instance_id, "export")?, "export")?;
        auth.reconnect_profile(text(input, "methodId").unwrap_or_default())
    };
    read().map_err(|error| error.wire(instance_id))
}

/// `provider.chatgpt.import-profile`: takes over a sign-in another server finished.
pub(crate) async fn import_profile(
    providers: &Arc<Providers>,
    input: &Value,
) -> Result<Value, Value> {
    let instance_id = text(input, "instanceId").unwrap_or_default();
    let import = async {
        let _changing = providers.auth.credential_changes.lock().await;
        let controller = controller(providers, instance_id, "import")?;
        check_shared_binding(providers, &controller, "start")?;
        let (flow, auth) = chatgpt(&controller, "import")?;
        let _held = auth.hold().await;
        let import = auth.check_import(&input["profile"]).await?;
        flow.adopt(
            auth.save_import(import),
            stop_sessions(providers, &controller),
        )
        .await
    };
    import
        .await
        .map_err(|error: SetupError| error.wire(instance_id))
}

/// `subscribeChatGptHandoff`: signs an account in for another server, which keeps nothing here,
/// and ends with the finished profile.
pub(crate) fn hand_off(
    input: &Value,
    owner: &str,
) -> Result<
    (
        tokio::sync::mpsc::Receiver<Vec<Value>>,
        tokio::sync::oneshot::Receiver<Value>,
    ),
    Value,
> {
    let instance_id = text(input, "instanceId").unwrap_or_default().to_owned();
    let auth = ChatGptAuth::for_handoff(input).map_err(|error| error.wire(&instance_id))?;
    let binding = ("t3", auth.key.clone());
    let flow = AuthFlow::new(&instance_id, binding, Backend::ChatGpt(auth.clone()));
    let mut states = flow.subscribe(owner);
    let started = flow.start(
        owner,
        Box::pin(async { Ok(()) }),
        Some("chatgpt".to_owned()),
        Some("server".to_owned()),
        text(input, "returnUrl").map(str::to_owned),
    );
    started.map_err(|error| error.wire(&instance_id))?;
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        // How it was before the start.
        let _ = states.recv().await;
        loop {
            let states = tokio::select! {
                states = states.recv() => states,
                () = tx.closed() => break,
            };
            let Some(state) = states.and_then(|mut states| states.pop()) else {
                break;
            };
            let phase = state["phase"].as_str().unwrap_or_default().to_owned();
            let next = if phase == "succeeded" {
                match auth.export_profile() {
                    Ok(profile) => json!({"phase": "finished", "profile": profile}),
                    Err(error) => {
                        let _ = failed_tx.send(error.wire(&instance_id));
                        break;
                    }
                }
            } else {
                json!({"phase": "auth", "state": state})
            };
            let is_over = matches!(phase.as_str(), "succeeded" | "failed" | "cancelled");
            if tx.send(vec![next]).await.is_err() || is_over {
                break;
            }
        }
        flow.close();
    });
    Ok((rx, failed_rx))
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
            let stop = stop_sessions(providers, &flow);
            match flow {
                Controller::Flow(flow) => flow.start(
                    owner,
                    stop,
                    text(input, "methodId").map(str::to_owned),
                    text(input, "callbackMode").map(str::to_owned),
                    text(input, "returnUrl")
                        .and_then(super::chatgpt_auth::return_url)
                        .or_else(|| return_page(providers)),
                ),
                Controller::Cursor(auth) => auth.start(owner, stop).await,
                Controller::Antigravity(instance) => instance.sign_in.start(owner, stop).await,
            }
            .map_err(wire)
        }
        "provider.auth.respond" => {
            let interaction = text(input, "interactionId").unwrap_or_default();
            let response = &input["response"];
            match controller(providers, instance_id, "respond").map_err(wire)? {
                Controller::Flow(flow) => flow.respond(owner, flow_id, interaction, response),
                Controller::Cursor(_) => Err(SetupError::new(
                    "respond",
                    "This provider does not accept this sign-in interaction.",
                )),
                Controller::Antigravity(instance) => {
                    instance
                        .sign_in
                        .respond(owner, flow_id, interaction, response)
                }
            }
            .map_err(wire)
        }
        "provider.auth.complete" => {
            let callback = text(input, "callbackUrl").unwrap_or_default();
            match controller(providers, instance_id, "complete").map_err(wire)? {
                Controller::Flow(flow) => flow.complete(owner, flow_id, callback),
                Controller::Cursor(_) => Err(SetupError::new(
                    "complete",
                    "Finish signing in on the page that opened. No redirect URL is needed.",
                )),
                Controller::Antigravity(instance) => {
                    instance.sign_in.complete(owner, flow_id, callback).await
                }
            }
            .map_err(wire)
        }
        "provider.auth.cancel" => {
            match controller(providers, instance_id, "cancel").map_err(wire)? {
                Controller::Flow(flow) => flow.cancel(owner, flow_id).await,
                Controller::Cursor(auth) => auth.cancel(owner, flow_id).await,
                Controller::Antigravity(instance) => instance.sign_in.cancel(owner, flow_id),
            }
            .map_err(wire)
        }
        "provider.auth.removeMethod" => {
            let _changing = providers.auth.credential_changes.lock().await;
            let flow = controller(providers, instance_id, "removeMethod").map_err(wire)?;
            check_shared_binding(providers, &flow, "removeMethod").map_err(wire)?;
            let Controller::Flow(flow) = flow else {
                return Err(wire(SetupError::new(
                    "removeMethod",
                    "This provider does not support removing saved sign-in methods.",
                )));
            };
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
    let stop = stop_sessions(providers, &flow);
    match flow {
        Controller::Flow(flow) => flow.logout(stop).await,
        Controller::Cursor(auth) => auth.logout(stop).await,
        Controller::Antigravity(instance) => instance.sign_in.logout(stop).await,
    }
}

/// `tryHandlePromptCommand`: `/logout` sent to a provider that signs out from chat (Grok
/// Build, Antigravity) signs it out; `false` for any other message.
pub(crate) async fn try_handle_prompt_command(
    providers: &Arc<Providers>,
    instance_id: &str,
    text: &str,
    has_attachments: bool,
    sent_by_person: bool,
) -> Result<bool, SetupError> {
    let is_logout_prompt = |controller: &Controller| {
        matches!(
            controller,
            Controller::Cursor(_) | Controller::Antigravity(_)
        ) && !has_attachments
            && crate::orchestration::title_prompt::js_trim(text) == "/logout"
    };
    let Lookup::Controller(found) = lookup(providers, instance_id) else {
        return Ok(false);
    };
    if !is_logout_prompt(&found) {
        return Ok(false);
    }
    if !sent_by_person {
        return Err(SetupError::new(
            "logout",
            "Only a person can sign out of a provider from chat. Sign out in Settings.",
        ));
    }
    let _changing = providers.auth.credential_changes.lock().await;
    let controller = controller(providers, instance_id, "logout")?;
    if !is_logout_prompt(&controller) {
        return Ok(false);
    }
    check_shared_binding(providers, &controller, "logout")?;
    let stop = stop_sessions(providers, &controller);
    match controller {
        Controller::Flow(flow) => flow.logout(stop).await,
        Controller::Cursor(auth) => auth.logout(stop).await,
        Controller::Antigravity(instance) => instance.sign_in.logout(stop).await,
    }?;
    Ok(true)
}

impl Controller {
    fn subscribe(&self, owner: &str) -> tokio::sync::mpsc::Receiver<Vec<Value>> {
        match self {
            Self::Flow(flow) => flow.subscribe(owner),
            Self::Cursor(auth) => auth.subscribe(owner),
            Self::Antigravity(instance) => instance.sign_in.subscribe(owner),
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Flow(a), Self::Flow(b)) => Arc::ptr_eq(a, b),
            (Self::Cursor(a), Self::Cursor(b)) => Arc::ptr_eq(a, b),
            (Self::Antigravity(a), Self::Antigravity(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

/// `provider.auth.subscribe`: the controller's states, moving to the rebuilt controller when a
/// settings change replaces it, and failing once the instance has none (removed, or a driver
/// without sign-in). The second receiver carries that failure.
pub(crate) fn subscribe(
    providers: &Arc<Providers>,
    input: &Value,
    owner: &str,
    mut settings_changes: tokio::sync::broadcast::Receiver<serde_json::Map<String, Value>>,
) -> Result<
    (
        tokio::sync::mpsc::Receiver<Vec<Value>>,
        tokio::sync::oneshot::Receiver<Value>,
    ),
    Value,
> {
    use tokio::sync::broadcast::error::RecvError;
    let instance_id = text(input, "instanceId").unwrap_or_default().to_owned();
    let mut current =
        controller(providers, &instance_id, "subscribe").map_err(|e| e.wire(&instance_id))?;
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    let (failed_tx, failed_rx) = tokio::sync::oneshot::channel();
    let providers = providers.clone();
    let owner = owner.to_owned();
    tokio::spawn(async move {
        let mut watching = true;
        loop {
            let mut states = current.subscribe(&owner);
            let next = loop {
                let change = async {
                    if watching {
                        settings_changes.recv().await
                    } else {
                        std::future::pending().await
                    }
                };
                tokio::select! {
                    state = states.recv() => match state {
                        Some(state) => {
                            if tx.send(state).await.is_err() {
                                return;
                            }
                        }
                        None => return,
                    },
                    change = change => {
                        if matches!(change, Err(RecvError::Closed)) {
                            watching = false;
                            continue;
                        }
                        match controller(&providers, &instance_id, "subscribe") {
                            Ok(next) if !next.same(&current) => break next,
                            Ok(_) => {}
                            Err(error) => {
                                let _ = failed_tx.send(error.wire(&instance_id));
                                return;
                            }
                        }
                    }
                    () = tx.closed() => return,
                }
            };
            current = next;
        }
    });
    Ok((rx, failed_rx))
}
