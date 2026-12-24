//! One instance's sign-in state machine (`packages/provider-core/src/server/providerAuthFlow.ts`):
//! one flow at a time, owned by the client session that started it, whose state every
//! subscriber sees (other clients without its link, flow id or interaction). Drivers supply the
//! methods, the sign-in itself and sign-out ([`super::auth::Backend`]).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use super::auth::Backend;
use super::lock;

/// `ProviderSetupError` without its instance (added on the wire).
#[derive(Clone, Debug)]
pub(crate) struct SetupError {
    pub operation: String,
    pub detail: String,
    /// The failure behind it, as Node encodes the error's `cause`.
    pub cause: Option<Value>,
}

impl SetupError {
    pub fn new(operation: &str, detail: impl Into<String>) -> Self {
        Self {
            operation: operation.to_owned(),
            detail: detail.into(),
            cause: None,
        }
    }

    pub fn with_cause(mut self, cause: Value) -> Self {
        self.cause = Some(cause);
        self
    }

    pub fn wire(&self, instance_id: &str) -> Value {
        let mut error = json!({"_tag": "ProviderSetupError", "instanceId": instance_id,
            "operation": self.operation, "detail": self.detail});
        if let Some(cause) = &self.cause {
            error["cause"] = cause.clone();
        }
        error
    }
}

/// An agent's JSON-RPC error as Node encodes an `AcpRequestError` cause.
pub(crate) fn acp_request_cause(code: i64, message: &str, data: &Value) -> Value {
    let mut inner = json!({"code": code, "message": message});
    if !data.is_null() {
        inner["data"] = data.clone();
    }
    json!({"cause": inner, "message": message, "name": "AcpRequestError"})
}

pub(crate) type Respond = Arc<dyn Fn(&Value) -> Result<(), SetupError> + Send + Sync>;
pub(crate) type Complete = Arc<dyn Fn(&str) -> Result<(), SetupError> + Send + Sync>;
pub(crate) type Finalizer = Pin<Box<dyn Future<Output = ()> + Send>>;
/// `stopSessions`: releases the sessions that use the credentials being changed.
pub(crate) type StopSessions = Pin<Box<dyn Future<Output = Result<(), SetupError>> + Send>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Idle,
    Auth,
    Stopping,
}

struct Active {
    id: String,
    owner: String,
    expires_at_ms: i64,
    respond: Option<Respond>,
    complete: Option<Complete>,
    task: Option<tokio::task::JoinHandle<()>>,
    finalizers: Arc<Mutex<Vec<Finalizer>>>,
}

struct Inner {
    operation: Operation,
    active: Option<Active>,
    owner: Option<String>,
    state: Value,
}

pub(crate) struct AuthFlow {
    pub instance_id: String,
    /// `credentialBinding`: instances with the same owner and key share one sign-in.
    pub binding: (&'static str, String),
    backend: Backend,
    inner: Mutex<Inner>,
    changes: broadcast::Sender<(Option<String>, Value)>,
}

/// What a running sign-in uses to show its step (`ProviderAuthFlowContext`).
#[derive(Clone)]
pub(crate) struct FlowCtx {
    flow: Arc<AuthFlow>,
    pub flow_id: String,
    pub callback_mode: Option<String>,
    /// The page the browser goes back to.
    pub return_url: Option<String>,
    finalizers: Arc<Mutex<Vec<Finalizer>>>,
}

impl FlowCtx {
    /// Shows the next interaction; `respond` and `complete` answer it.
    pub fn set_interaction(
        &self,
        interaction: Value,
        respond: Option<Respond>,
        complete: Option<Complete>,
    ) {
        let mut inner = lock(&self.flow.inner);
        let Some(active) = inner.active.as_mut().filter(|a| a.id == self.flow_id) else {
            return;
        };
        active.respond = respond;
        active.complete = complete;
        let url = match interaction["type"].as_str() {
            Some("browser" | "deviceCode") => interaction["url"].clone(),
            _ => Value::Null,
        };
        self.flow.publish_locked(
            &mut inner,
            &self.flow_id,
            [
                ("phase", json!("waiting")),
                ("interaction", interaction),
                ("authorizationUrl", url),
                ("message", json!("Complete sign-in to continue.")),
            ],
        );
    }

    pub fn verifying(&self) {
        let mut inner = lock(&self.flow.inner);
        if let Some(active) = inner.active.as_mut().filter(|a| a.id == self.flow_id) {
            active.respond = None;
            active.complete = None;
        }
        self.flow.publish_locked(
            &mut inner,
            &self.flow_id,
            [
                ("phase", json!("verifying")),
                ("interaction", Value::Null),
                ("authorizationUrl", Value::Null),
                ("message", json!("Checking provider sign-in.")),
            ],
        );
    }

    /// Runs when the sign-in ends, however it ends (its scope's finalizers, last added first).
    pub fn add_finalizer(&self, finalizer: impl Future<Output = ()> + Send + 'static) {
        lock(&self.finalizers).push(Box::pin(finalizer));
    }
}

async fn run_finalizers(finalizers: &Mutex<Vec<Finalizer>>) {
    loop {
        let next = lock(finalizers).pop();
        match next {
            Some(finalizer) => finalizer.await,
            None => break,
        }
    }
}

const TIMEOUT: Duration = Duration::from_secs(300);

impl AuthFlow {
    pub fn new(instance_id: &str, binding: (&'static str, String), backend: Backend) -> Arc<Self> {
        let state = json!({
            "instanceId": instance_id, "phase": "idle", "flowId": null, "authorizationUrl": null,
            "expiresAt": null, "message": null, "interaction": null, "credentialOwner": binding.0,
        });
        let (changes, _) = broadcast::channel(256);
        let flow = Arc::new(Self {
            instance_id: instance_id.to_owned(),
            binding,
            backend,
            inner: Mutex::new(Inner {
                operation: Operation::Idle,
                active: None,
                owner: None,
                state,
            }),
            changes,
        });
        // Static method lists are known at once, as Node's forked refresh has run by the first read.
        if let Some(methods) = flow.backend.static_methods() {
            lock(&flow.inner).state["methods"] = json!(methods);
        } else {
            let refreshing = flow.clone();
            tokio::spawn(async move { refreshing.refresh_methods().await });
        }
        flow
    }

    fn empty(&self) -> Value {
        json!({
            "instanceId": self.instance_id, "phase": "idle", "flowId": null,
            "authorizationUrl": null, "expiresAt": null, "message": null, "interaction": null,
            "credentialOwner": self.binding.0,
        })
    }

    fn set_locked(&self, inner: &mut Inner, owner: Option<String>, state: Value) {
        inner.owner = owner.clone();
        inner.state = state.clone();
        let _ = self.changes.send((owner, state));
    }

    /// `publish`: patches the state while `flow_id` is still the active flow.
    fn publish_locked<const N: usize>(
        &self,
        inner: &mut Inner,
        flow_id: &str,
        patch: [(&str, Value); N],
    ) {
        let Some(owner) = inner
            .active
            .as_ref()
            .filter(|a| a.id == flow_id)
            .map(|a| a.owner.clone())
        else {
            return;
        };
        let mut state = inner.state.clone();
        for (key, value) in patch {
            state[key] = value;
        }
        self.set_locked(inner, Some(owner), state);
    }

    fn update_locked(&self, inner: &mut Inner, patch: impl FnOnce(&mut Value)) {
        let mut state = inner.state.clone();
        patch(&mut state);
        let owner = inner.owner.clone();
        self.set_locked(inner, owner, state);
    }

    /// `refreshMethods`.
    pub async fn refresh_methods(&self) {
        let result = self.backend.methods().await;
        let mut inner = lock(&self.inner);
        match result {
            Ok(methods) => {
                self.update_locked(&mut inner, |state| state["methods"] = json!(methods));
            }
            Err(error) => self.update_locked(&mut inner, |state| {
                if state["methods"].is_null() {
                    state["methods"] = json!([]);
                }
                state["message"] = json!(error.detail);
            }),
        }
    }

    fn enter(&self, inner: &mut Inner, operation: Operation) {
        inner.operation = operation;
        if let Some(shared) = self.backend.shared() {
            shared.set_changing(operation != Operation::Idle);
        }
    }

    /// `stopOwnedSessions`.
    fn stop_users(&self) {
        if let Some(shared) = self.backend.shared() {
            shared.stop_users();
        }
    }

    pub fn backend(&self) -> &Backend {
        &self.backend
    }

    /// Every change of the state, for something that acts on them.
    pub fn changes(&self) -> broadcast::Receiver<(Option<String>, Value)> {
        self.changes.subscribe()
    }

    /// `adoptCredentials`: `update` brings a sign-in made elsewhere, once nothing uses the old
    /// one any longer.
    pub async fn adopt(
        &self,
        update: impl Future<Output = Result<(), SetupError>>,
        stop_sessions: StopSessions,
    ) -> Result<Value, SetupError> {
        {
            let mut inner = lock(&self.inner);
            if inner.operation != Operation::Idle {
                return Err(SetupError::new(
                    "import",
                    "Finish or cancel the existing sign-in first.",
                ));
            }
            self.enter(&mut inner, Operation::Stopping);
        }
        let result = async {
            self.stop_users();
            stop_sessions.await?;
            update.await?;
            self.refresh_methods().await;
            Ok::<_, SetupError>(())
        }
        .await;
        let mut inner = lock(&self.inner);
        let mut state = self.empty();
        state["methods"] = methods_or_empty(&inner.state);
        match &result {
            Ok(()) => state["phase"] = json!("succeeded"),
            Err(error) => {
                state["phase"] = json!("failed");
                state["message"] = json!(self.backend.describe_failure(error));
            }
        }
        self.set_locked(&mut inner, None, state.clone());
        self.enter(&mut inner, Operation::Idle);
        result.map(|()| state)
    }

    pub fn is_changing(&self) -> bool {
        lock(&self.inner).operation != Operation::Idle
    }

    /// `invalidate`: another instance changed the shared sign-in.
    pub fn invalidate(&self) {
        let mut inner = lock(&self.inner);
        if inner.operation != Operation::Idle {
            return;
        }
        self.stop_users();
        let mut state = self.empty();
        state["methods"] = methods_or_empty(&inner.state);
        state["message"] = json!("This provider's shared sign-in changed.");
        self.set_locked(&mut inner, None, state);
    }

    pub fn supports_remove_method(&self) -> bool {
        self.backend.supports_remove_method()
    }

    pub fn start(
        self: &Arc<Self>,
        owner: &str,
        stop_sessions: StopSessions,
        method_id: Option<String>,
        callback_mode: Option<String>,
        return_url: Option<String>,
    ) -> Result<Value, SetupError> {
        let mut inner = lock(&self.inner);
        if inner.operation == Operation::Auth
            && inner.active.as_ref().is_some_and(|a| a.owner == owner)
        {
            return Ok(inner.state.clone());
        }
        if inner.operation != Operation::Idle {
            return Err(SetupError::new(
                "start",
                "Provider setup is already in progress.",
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let expires_at_ms = crate::time::now_ms() + TIMEOUT.as_millis() as i64;
        let finalizers: Arc<Mutex<Vec<Finalizer>>> = Arc::default();
        inner.active = Some(Active {
            id: id.clone(),
            owner: owner.to_owned(),
            expires_at_ms,
            respond: None,
            complete: None,
            task: None,
            finalizers: finalizers.clone(),
        });
        self.enter(&mut inner, Operation::Auth);
        let mut state = self.empty();
        state["methods"] = methods_or_empty(&inner.state);
        state["phase"] = json!("starting");
        state["flowId"] = json!(id);
        state["expiresAt"] = json!(crate::time::format_iso(expires_at_ms));
        state["message"] = json!("Starting sign-in.");
        self.set_locked(&mut inner, Some(owner.to_owned()), state.clone());
        let ctx = FlowCtx {
            flow: self.clone(),
            flow_id: id.clone(),
            callback_mode,
            return_url,
            finalizers,
        };
        let flow = self.clone();
        let task = tokio::spawn(async move { flow.run(ctx, method_id, stop_sessions).await });
        if let Some(active) = inner.active.as_mut() {
            active.task = Some(task);
        }
        Ok(state)
    }

    async fn run(self: Arc<Self>, ctx: FlowCtx, method_id: Option<String>, stop: StopSessions) {
        let flow_id = ctx.flow_id.clone();
        let finalizers = ctx.finalizers.clone();
        let attempt = async {
            let methods = self.backend.methods().await?;
            {
                let mut inner = lock(&self.inner);
                self.publish_locked(&mut inner, &flow_id, [("methods", json!(methods))]);
            }
            let method = method_id
                .or_else(|| self.backend.default_method())
                .or_else(|| {
                    methods
                        .first()
                        .and_then(|m| m["id"].as_str())
                        .map(str::to_owned)
                });
            let Some(method) = method.filter(|id| methods.iter().any(|m| m["id"] == *id)) else {
                return Err(SetupError::new(
                    "start",
                    "The provider did not advertise this sign-in method.",
                ));
            };
            stop.await?;
            self.stop_users();
            self.backend.authenticate(&method, ctx).await
        };
        let result = match tokio::time::timeout(TIMEOUT, attempt).await {
            Ok(result) => result,
            Err(_) => Err(SetupError::new("start", "Sign-in expired. Start again.")),
        };
        run_finalizers(&finalizers).await;
        {
            let mut inner = lock(&self.inner);
            if inner.active.as_ref().is_none_or(|a| a.id != flow_id) {
                return;
            }
            self.enter(&mut inner, Operation::Stopping);
        }
        if self.backend.refresh_methods_after_auth() {
            self.refresh_methods().await;
        }
        let mut inner = lock(&self.inner);
        if inner.active.as_ref().is_none_or(|a| a.id != flow_id) {
            return;
        }
        let message = match &result {
            Ok(()) => "Sign-in complete.".to_owned(),
            Err(error) => self.backend.describe_failure(error),
        };
        self.publish_locked(
            &mut inner,
            &flow_id,
            [
                (
                    "phase",
                    json!(if result.is_ok() {
                        "succeeded"
                    } else {
                        "failed"
                    }),
                ),
                ("interaction", Value::Null),
                ("authorizationUrl", Value::Null),
                ("expiresAt", Value::Null),
                ("message", json!(message)),
            ],
        );
        inner.active = None;
        self.enter(&mut inner, Operation::Idle);
    }

    /// `requireFlow`.
    fn require_flow<'a>(
        &self,
        inner: &'a mut Inner,
        owner: &str,
        id: &str,
    ) -> Result<&'a mut Active, SetupError> {
        let auth = inner.operation == Operation::Auth;
        match inner.active.as_mut() {
            Some(active)
                if auth
                    && active.owner == owner
                    && active.id == id
                    && crate::time::now_ms() < active.expires_at_ms =>
            {
                Ok(active)
            }
            _ => Err(SetupError::new(
                "respond",
                "This sign-in is no longer active in this client.",
            )),
        }
    }

    pub fn respond(
        &self,
        owner: &str,
        flow_id: &str,
        interaction_id: &str,
        response: &Value,
    ) -> Result<Value, SetupError> {
        let callback = {
            let mut inner = lock(&self.inner);
            let interaction = inner.state["interaction"].clone();
            let active = self.require_flow(&mut inner, owner, flow_id)?;
            match &active.respond {
                Some(respond)
                    if interaction["id"] == interaction_id
                        && interaction["type"] == response["type"] =>
                {
                    respond.clone()
                }
                _ => {
                    return Err(SetupError::new(
                        "respond",
                        "This sign-in interaction is no longer available.",
                    ));
                }
            }
        };
        callback(response)?;
        Ok(lock(&self.inner).state.clone())
    }

    pub fn complete(
        &self,
        owner: &str,
        flow_id: &str,
        callback_url: &str,
    ) -> Result<Value, SetupError> {
        let callback = {
            let mut inner = lock(&self.inner);
            let waiting = inner.state["phase"] == "waiting";
            let interaction = inner.state["interaction"].clone();
            let active = self.require_flow(&mut inner, owner, flow_id)?;
            match &active.complete {
                Some(complete)
                    if waiting
                        && interaction["type"] == "browser"
                        && interaction["acceptsCallback"] == true =>
                {
                    complete.clone()
                }
                _ => {
                    return Err(SetupError::new(
                        "complete",
                        "This sign-in does not accept a redirect URL.",
                    ));
                }
            }
        };
        callback(callback_url)?;
        Ok(lock(&self.inner).state.clone())
    }

    /// Stops a flow's task and runs what its sign-in left to clean up.
    async fn stop_flow(active: Active) {
        if let Some(task) = active.task {
            task.abort();
            let _ = task.await;
        }
        run_finalizers(&active.finalizers).await;
    }

    pub async fn cancel(&self, owner: &str, flow_id: &str) -> Result<Value, SetupError> {
        let active = {
            let mut inner = lock(&self.inner);
            self.require_flow(&mut inner, owner, flow_id)?;
            self.publish_locked(
                &mut inner,
                flow_id,
                [
                    ("phase", json!("cancelled")),
                    ("interaction", Value::Null),
                    ("authorizationUrl", Value::Null),
                    ("expiresAt", Value::Null),
                    ("message", json!("Sign-in cancelled.")),
                ],
            );
            self.enter(&mut inner, Operation::Stopping);
            inner.active.take()
        };
        if let Some(active) = active {
            Self::stop_flow(active).await;
        }
        let mut inner = lock(&self.inner);
        self.enter(&mut inner, Operation::Idle);
        Ok(inner.state.clone())
    }

    pub async fn logout(&self, stop_sessions: StopSessions) -> Result<Value, SetupError> {
        let active = {
            let mut inner = lock(&self.inner);
            if !matches!(inner.operation, Operation::Idle | Operation::Auth) {
                return Err(SetupError::new(
                    "logout",
                    "Provider setup is already stopping.",
                ));
            }
            self.enter(&mut inner, Operation::Stopping);
            inner.active.take()
        };
        let result = async {
            if let Some(active) = active {
                Self::stop_flow(active).await;
            }
            stop_sessions.await?;
            self.stop_users();
            let message = self.backend.logout().await?;
            if self.backend.refresh_methods_after_auth() {
                self.refresh_methods().await;
            }
            Ok::<_, SetupError>(message)
        }
        .await;
        let mut inner = lock(&self.inner);
        let mut state = self.empty();
        state["methods"] = methods_or_empty(&inner.state);
        match &result {
            Ok(message) => {
                state["message"] = json!(message.as_deref().unwrap_or("Signed out."));
            }
            Err(_) => {
                state["phase"] = json!("failed");
                state["message"] = json!("Could not sign out. Try again.");
            }
        }
        self.set_locked(&mut inner, None, state.clone());
        self.enter(&mut inner, Operation::Idle);
        result.map(|_| state)
    }

    pub async fn remove_method(&self, method_id: &str) -> Result<Value, SetupError> {
        {
            let mut inner = lock(&self.inner);
            if inner.operation != Operation::Idle {
                return Err(SetupError::new(
                    "removeMethod",
                    "Finish or cancel the existing sign-in first.",
                ));
            }
            self.enter(&mut inner, Operation::Stopping);
        }
        let result = async {
            self.backend.remove_method(method_id).await?;
            self.backend.methods().await
        }
        .await;
        let mut inner = lock(&self.inner);
        self.enter(&mut inner, Operation::Idle);
        let methods = result?;
        let mut state = self.empty();
        state["methods"] = json!(methods);
        self.set_locked(&mut inner, None, state.clone());
        Ok(state)
    }

    /// `subscribe`: the state now and every change, without another client's flow details.
    pub fn subscribe(self: &Arc<Self>, owner: &str) -> mpsc::Receiver<Vec<Value>> {
        let (tx, rx) = mpsc::channel(64);
        let (mut changes, current) = {
            let inner = lock(&self.inner);
            (
                self.changes.subscribe(),
                (inner.owner.clone(), inner.state.clone()),
            )
        };
        let flow = self.clone();
        let owner = owner.to_owned();
        tokio::spawn(async move {
            if tx.send(vec![flow.view(&owner, current)]).await.is_err() {
                return;
            }
            loop {
                let next = tokio::select! {
                    next = changes.recv() => next,
                    () = tx.closed() => return,
                };
                match next {
                    Ok(change) => {
                        if tx.send(vec![flow.view(&owner, change)]).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        rx
    }

    fn view(&self, owner: &str, (state_owner, mut state): (Option<String>, Value)) -> Value {
        if state_owner.is_none() || state_owner.as_deref() == Some(owner) {
            return state;
        }
        let in_progress = lock(&self.inner).active.is_some();
        state["flowId"] = Value::Null;
        state["authorizationUrl"] = Value::Null;
        state["interaction"] = Value::Null;
        state["expiresAt"] = Value::Null;
        if in_progress {
            state["message"] = json!("Sign-in is in progress in another client.");
        }
        state
    }

    /// The scope closing (settings rebuilt the instance): the running flow stops.
    pub fn close(&self) {
        let active = lock(&self.inner).active.take();
        if let Some(active) = active {
            tokio::spawn(Self::stop_flow(active));
        }
    }
}

fn methods_or_empty(state: &Value) -> Value {
    if state["methods"].is_null() {
        json!([])
    } else {
        state["methods"].clone()
    }
}

/// A browser link a CLI printed, kept when it is one of `hosts` (`claudeSignInUrl`).
pub(crate) fn https_link(text: &str, hosts: &[&str]) -> Option<String> {
    let text = text.trim();
    if text.len() > 16_384 || text.chars().any(char::is_whitespace) {
        return None;
    }
    let url = url::Url::parse(text).ok()?;
    let host = url.host_str()?;
    let ok = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && hosts
            .iter()
            .any(|allowed| host == *allowed || host.ends_with(&format!(".{allowed}")));
    ok.then(|| text.to_owned())
}
