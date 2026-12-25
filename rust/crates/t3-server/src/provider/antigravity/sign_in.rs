//! Signing an Antigravity instance in and out (`AntigravityAuth.ts`, `antigravityCallback.ts`).
//! agy keeps the credentials; T3 shows its Google link and hands back what Google's page gave.

use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::AbortHandle;

use super::super::acp::AcpError;
use super::super::auth_flow::{SetupError, StopSessions};
use super::super::lock;
use super::agent::{Helper, LinkSink, StartError, code_login};
use super::profile::{self, Authorization, LinkKind};
use super::runtime::Instance;

const TIMEOUT: Duration = Duration::from_secs(300);
/// Once it answers, a healthy agent shows the Google link within seconds; its bundled Python has no
/// IPv4 fallback, so broken IPv6 stalls every request. Its start is timed apart: the runtime unpacks
/// itself on every launch.
const NO_LINK_HINT: Duration = Duration::from_secs(30);
const STARTUP_HINT: Duration = Duration::from_secs(90);
const NOT_STARTED: &str = "Antigravity has not started after 90 seconds. Its runtime may be stuck starting on this machine.";
const NOT_RESPONDING: &str =
    "Antigravity did not respond. Its runtime may not run on this machine.";
const NO_LINK: &str = "Antigravity has not reached Google after 30 seconds. Check this machine's network connection. Broken IPv6 is a common cause.";
const UNREACHABLE: &str = "Antigravity could not reach Google. Check this machine's network connection, then start sign-in again.";
const NOT_FORWARDED: &str = "Could not deliver the sign-in response. Start sign-in again.";
const EXPIRED: &str = "Google sign-in expired. Start sign-in again.";
const NO_FOLDER: &str = "Could not create an Antigravity setup workspace.";
const CODE_FIELD: &str = "code";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Idle,
    Auth,
    Logout,
    Cancel,
    Closed,
}

struct Flow {
    id: String,
    owner: String,
    expires_at: i64,
    pending: Option<Authorization>,
    initialized: bool,
    /// Google's answer was handed on; a second one is not taken.
    answered: bool,
    submit: Option<oneshot::Sender<String>>,
    tasks: Vec<AbortHandle>,
}

/// What subscribers see: the flow's owner sees all of it.
#[derive(Clone)]
struct Shown {
    owner: Option<String>,
    state: Value,
    by_code: bool,
}

struct Inner {
    operation: Operation,
    flow: Option<Flow>,
    shown: Shown,
}

pub(crate) struct SignIn {
    me: Weak<Instance>,
    pub instance_id: String,
    pub binding: (&'static str, String),
    uses_browser: bool,
    inner: Mutex<Inner>,
    shown: watch::Sender<Shown>,
    /// Ends every process of the instance that is not a thread's session.
    stops: broadcast::Sender<()>,
}

fn setup(operation: &str, detail: &str) -> SetupError {
    SetupError::new(operation, detail)
}

/// `safeAuthFailure`: T3's own texts pass; the agent's are only recognised.
fn describe(error: &StartError, uses_browser: bool) -> String {
    match error {
        StartError::Setup(error) => return error.detail.clone(),
        StartError::Exited(status) => {
            return format!("Antigravity exited unexpectedly{status}. Start sign-in again.");
        }
        StartError::Acp {
            method,
            error: AcpError::Rpc { code, message, .. },
        } if *code != 0 => {
            let lower = message.to_lowercase();
            if message.contains("SUBSCRIPTION_REQUIRED") {
                return "Google requires an eligible Antigravity subscription for this account."
                    .into();
            }
            if ["access_denied", "denied access", "cancelled"]
                .iter()
                .any(|text| lower.contains(text))
            {
                return "Google sign-in was not approved. Start sign-in again.".into();
            }
            if *method == "session/new" && *code == -32603 {
                return "Antigravity authenticated, but could not initialize a session or load models."
                    .into();
            }
            if !uses_browser && *code == -32602 {
                return "Antigravity rejected the configured credentials. Check the provider settings."
                    .into();
            }
        }
        StartError::Acp { .. } => {}
    }
    if uses_browser {
        "Google sign-in failed. Start sign-in again."
    } else {
        "Antigravity could not authenticate with the configured credentials."
    }
    .into()
}

/// `validateAntigravityCallbackUrl`.
fn callback(pending: &Authorization, text: &str) -> Result<url::Url, SetupError> {
    let invalid = |detail: &str| setup("complete", detail);
    let foreign = || invalid("This redirect URL does not belong to the current sign-in.");
    if text.encode_utf16().count() > 16_384 {
        return Err(invalid("The sign-in response URL is too long."));
    }
    let callback = url::Url::parse(text)
        .map_err(|_| invalid("Paste the complete redirect URL from the Google sign-in page."))?;
    let expected = url::Url::parse(&pending.redirect).map_err(|_| foreign())?;
    if callback.scheme() != "http"
        || callback.host_str() != Some("127.0.0.1")
        || callback.origin() != expected.origin()
        || callback.path() != expected.path()
        || !callback.username().is_empty()
        || callback
            .password()
            .is_some_and(|password| !password.is_empty())
        || callback.fragment().is_some_and(|hash| !hash.is_empty())
    {
        return Err(foreign());
    }
    let all = |name: &str| -> Vec<String> {
        let pairs = callback.query_pairs().filter(|(key, _)| key == name);
        pairs.map(|(_, value)| value.into_owned()).collect()
    };
    if all("state") != [pending.state.as_str()] {
        return Err(foreign());
    }
    let (codes, errors) = (all("code"), all("error"));
    let one = |values: &[String]| values.len() == 1 && !values[0].is_empty();
    if !(one(&codes) && errors.is_empty() || one(&errors) && codes.is_empty()) {
        return Err(invalid(
            "The redirect URL must contain one Google sign-in response.",
        ));
    }
    let issuers = all("iss");
    if issuers.len() > 1
        || issuers
            .iter()
            .any(|issuer| issuer != "https://accounts.google.com")
    {
        return Err(invalid(
            "The redirect URL is not a Google sign-in response.",
        ));
    }
    Ok(callback)
}

/// `forwardAntigravityCallback`: no proxy, no redirect, and nothing of the answer is kept.
async fn forward(callback: url::Url) -> bool {
    let client = crate::http_client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build();
    let Ok(client) = client else {
        return false;
    };
    match client.get(callback).send().await {
        Ok(answer) if answer.status().is_success() => answer.bytes().await.is_ok(),
        _ => false,
    }
}

impl SignIn {
    pub(super) fn new(me: Weak<Instance>, instance_id: &str, uses_browser: bool) -> Self {
        let shown = Shown {
            owner: None,
            state: Self::empty(instance_id),
            by_code: false,
        };
        Self {
            me,
            instance_id: instance_id.to_owned(),
            binding: ("provider", format!("antigravity:{instance_id}")),
            uses_browser,
            inner: Mutex::new(Inner {
                operation: Operation::Idle,
                flow: None,
                shown: shown.clone(),
            }),
            shown: watch::channel(shown).0,
            stops: broadcast::channel(1).0,
        }
    }

    fn empty(instance_id: &str) -> Value {
        json!({"instanceId": instance_id, "phase": "idle", "flowId": null,
            "authorizationUrl": null, "expiresAt": null, "message": null})
    }

    pub(super) fn instance(&self) -> Option<Arc<Instance>> {
        self.me.upgrade()
    }

    fn show(&self, inner: &mut Inner, owner: Option<String>, state: Value) {
        inner.shown = Shown {
            owner,
            state,
            by_code: inner.shown.by_code,
        };
        self.shown.send_replace(inner.shown.clone());
    }

    /// A patch over what the flow shows.
    fn patch(&self, inner: &mut Inner, patch: Value) -> Value {
        let mut state = inner.shown.state.clone();
        if let (Value::Object(state), Value::Object(patch)) = (&mut state, patch) {
            state.extend(patch);
        }
        let owner = inner.shown.owner.clone();
        self.show(inner, owner, state.clone());
        state
    }

    pub(crate) fn is_changing(&self) -> bool {
        lock(&self.inner).operation != Operation::Idle
    }

    fn refusal(operation: Operation) -> StartError {
        StartError::setup(
            "startProcess",
            if operation == Operation::Closed {
                "This Antigravity session belongs to a provider instance that was reconfigured. Send the message again to start a new session."
            } else {
                "Antigravity sign-in or sign-out is in progress. Try again after it finishes."
            },
        )
    }

    /// `withProcess`: runs a task with a process of its own unless the sign-in is changing, and
    /// drops it when that starts.
    pub(crate) async fn with_process<T>(
        &self,
        task: impl Future<Output = Result<T, StartError>>,
    ) -> Result<T, StartError> {
        let mut stopped = {
            let inner = lock(&self.inner);
            if inner.operation != Operation::Idle {
                return Err(Self::refusal(inner.operation));
            }
            self.stops.subscribe()
        };
        tokio::select! {
            done = task => done,
            _ = stopped.recv() => Err(Self::refusal(lock(&self.inner).operation)),
        }
    }

    pub(crate) async fn start(&self, owner: &str, stop: StopSessions) -> Result<Value, SetupError> {
        let Some(instance) = self.me.upgrade() else {
            return Err(setup("start", "Antigravity setup is already in progress."));
        };
        let mut inner = lock(&self.inner);
        if inner.operation == Operation::Auth
            && inner.flow.as_ref().is_some_and(|flow| flow.owner == owner)
        {
            return Ok(inner.shown.state.clone());
        }
        if inner.operation != Operation::Idle {
            return Err(setup("start", "Antigravity setup is already in progress."));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let expires_at = crate::time::now_ms() + TIMEOUT.as_millis() as i64;
        let mut state = Self::empty(&self.instance_id);
        state["phase"] = json!("starting");
        state["flowId"] = json!(id);
        state["expiresAt"] = json!(crate::time::format_iso(expires_at));
        state["message"] = json!(if self.uses_browser {
            "Starting Google sign-in."
        } else {
            "Checking credentials."
        });
        inner.operation = Operation::Auth;
        inner.shown.by_code = false;
        self.show(&mut inner, Some(owner.to_owned()), state.clone());
        let flow_id = id.clone();
        let task = tokio::spawn(async move {
            let sign_in = &instance.sign_in;
            let result = tokio::time::timeout(TIMEOUT, sign_in.run(&instance, &flow_id, stop));
            let result = match result.await {
                Ok(result) => result.map_err(|error| describe(&error, sign_in.uses_browser)),
                Err(_) => Err(sign_in.expired()),
            };
            sign_in.finish(&flow_id, result);
        });
        inner.flow = Some(Flow {
            id,
            owner: owner.to_owned(),
            expires_at,
            pending: None,
            initialized: false,
            answered: false,
            submit: None,
            tasks: vec![task.abort_handle()],
        });
        Ok(state)
    }

    fn expired(&self) -> String {
        let inner = lock(&self.inner);
        let is_initialized = inner.flow.as_ref().is_some_and(|flow| flow.initialized);
        if inner.shown.state["phase"] != "starting" {
            EXPIRED
        } else if is_initialized {
            UNREACHABLE
        } else {
            NOT_RESPONDING
        }
        .to_owned()
    }

    fn finish(&self, flow_id: &str, result: Result<(), String>) {
        let mut inner = lock(&self.inner);
        if inner.flow.take_if(|flow| flow.id == flow_id).is_none() {
            return;
        }
        inner.operation = Operation::Idle;
        let (phase, message) = match result {
            Ok(()) if self.uses_browser => ("succeeded", "Signed in with Google.".to_owned()),
            Ok(()) => ("succeeded", "Connected to Antigravity.".to_owned()),
            Err(message) => ("failed", message),
        };
        self.patch(
            &mut inner,
            json!({"phase": phase, "authorizationUrl": null, "expiresAt": null,
                "message": message}),
        );
    }

    /// `receiveAuthorizationUrl`.
    fn receive(&self, flow_id: &str, link: Authorization, kind: LinkKind) -> bool {
        let mut inner = lock(&self.inner);
        if inner.operation != Operation::Auth {
            return true;
        }
        let Some(flow) = inner.flow.as_mut().filter(|flow| flow.id == flow_id) else {
            return true;
        };
        if let Some(pending) = &flow.pending {
            return pending.url == link.url;
        }
        let url = link.url.clone();
        flow.pending = Some(link);
        inner.shown.by_code = kind == LinkKind::Code;
        let message = match kind {
            LinkKind::Loopback => {
                "Open the Google sign-in link. If you are remote, paste the redirect URL here."
            }
            LinkKind::Code => {
                "Open the Google sign-in link, then paste the code from the Antigravity page here."
            }
        };
        self.patch(
            &mut inner,
            json!({"phase": "waiting", "authorizationUrl": url, "message": message}),
        );
        true
    }

    async fn hint(&self, flow_id: &str, after: Duration, message: &str) {
        tokio::time::sleep(after).await;
        {
            let mut inner = lock(&self.inner);
            let is_current = inner.flow.as_ref().is_some_and(|flow| flow.id == flow_id);
            if is_current && inner.shown.state["phase"] == "starting" {
                self.patch(&mut inner, json!({"message": message}));
            }
        }
        std::future::pending::<()>().await;
    }

    async fn run(
        &self,
        instance: &Arc<Instance>,
        flow_id: &str,
        stop: StopSessions,
    ) -> Result<(), StartError> {
        let stopped = stop.await;
        let _ = self.stops.send(());
        stopped.map_err(StartError::Setup)?;
        let by_code = instance.auth.method == "oauth-personal";
        if by_code {
            let (submit, code) = oneshot::channel();
            if let Some(flow) = lock(&self.inner).flow.as_mut() {
                flow.submit = Some(submit);
            }
            let on_link = |link: &str| {
                profile::authorization(link, LinkKind::Code)
                    .is_some_and(|link| self.receive(flow_id, link, LinkKind::Code))
                    .then_some(())
                    .ok_or_else(|| StartError::setup("start", ""))
            };
            code_login(instance, on_link, code).await?;
        }
        // Two different links at once: which one Google answers cannot be told.
        let (confused, mut is_confused) = mpsc::unbounded_channel();
        let on_link: Option<LinkSink> = (!by_code).then(|| {
            let (me, flow_id) = (self.me.clone(), flow_id.to_owned());
            Arc::new(move |link: Authorization| {
                if let Some(instance) = me.upgrade()
                    && !instance.sign_in.receive(&flow_id, link, LinkKind::Loopback)
                {
                    let _ = confused.send(());
                }
            }) as LinkSink
        });
        let signing_in = async {
            let mut session =
                Helper::launch(instance, "t3-antigravity-setup-", NO_FOLDER, on_link).await?;
            tokio::select! {
                done = session.initialize(instance) => done?,
                () = self.hint(flow_id, STARTUP_HINT, NOT_STARTED) => {}
            }
            if let Some(flow) = lock(&self.inner).flow.as_mut() {
                flow.initialized = true;
            }
            tokio::select! {
                done = session.open(instance) => done?,
                () = self.hint(flow_id, NO_LINK_HINT, NO_LINK) => {}
            }
            {
                let mut inner = lock(&self.inner);
                let flow = inner.flow.as_mut().filter(|flow| flow.id == flow_id);
                if let Some(flow) = flow {
                    flow.pending = None;
                    self.patch(
                        &mut inner,
                        json!({"phase": "verifying", "authorizationUrl": null,
                            "message": "Checking Antigravity access and models."}),
                    );
                }
            }
            instance.signed_in().await;
            instance.publish_catalog(&mut session).await;
            session.close().await;
            Ok(())
        };
        let is_confused = async {
            match is_confused.recv().await {
                Some(()) => {}
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            done = signing_in => done,
            () = is_confused => Err(StartError::transport(
                "authenticate",
                "Antigravity started more than one Google sign-in request.",
            )),
        }
    }

    /// `requireFlow`.
    fn require<'a>(
        inner: &'a mut Inner,
        owner: &str,
        flow_id: &str,
        operation: &str,
    ) -> Result<&'a mut Flow, SetupError> {
        let flow = inner
            .flow
            .as_mut()
            .filter(|flow| flow.id == flow_id && flow.owner == owner)
            .ok_or_else(|| {
                setup(
                    operation,
                    "This sign-in is no longer active in this client.",
                )
            })?;
        if crate::time::now_ms() >= flow.expires_at {
            return Err(setup(operation, EXPIRED));
        }
        Ok(flow)
    }

    fn verifying(&self, inner: &mut Inner) -> Value {
        self.patch(
            inner,
            json!({"phase": "verifying", "authorizationUrl": null,
                "message": "Waiting for Google to finish sign-in."}),
        )
    }

    /// The address Google sent the browser to, passed on to the port agy listens on.
    pub(crate) async fn complete(
        &self,
        owner: &str,
        flow_id: &str,
        callback_url: &str,
    ) -> Result<Value, SetupError> {
        let (done, forwarded) = oneshot::channel();
        {
            let mut inner = lock(&self.inner);
            let flow = Self::require(&mut inner, owner, flow_id, "complete")?;
            let Some(pending) = flow.pending.as_ref().filter(|_| !flow.answered) else {
                return Err(setup(
                    "complete",
                    if flow.answered {
                        "The sign-in response was already sent. Wait for Google to finish."
                    } else {
                        "Wait for the Google sign-in link before you send a redirect URL."
                    },
                ));
            };
            let callback = callback(pending, callback_url)?;
            flow.answered = true;
            let task = tokio::spawn(async move {
                let _ = done.send(forward(callback).await);
            });
            flow.tasks.push(task.abort_handle());
            self.verifying(&mut inner);
        }
        if forwarded.await != Ok(true) {
            self.stop_flow(flow_id, "failed", NOT_FORWARDED);
            return Err(setup("complete", NOT_FORWARDED));
        }
        Ok(lock(&self.inner).shown.state.clone())
    }

    /// The code Google's page showed.
    pub(crate) fn respond(
        &self,
        owner: &str,
        flow_id: &str,
        interaction_id: &str,
        response: &Value,
    ) -> Result<Value, SetupError> {
        let mut inner = lock(&self.inner);
        let flow = Self::require(&mut inner, owner, flow_id, "respond")?;
        let pending = flow
            .pending
            .as_ref()
            .filter(|_| flow.submit.is_some() && !flow.answered);
        let Some(pending) = pending else {
            return Err(setup(
                "respond",
                if flow.answered {
                    "The sign-in response was already sent. Wait for Google to finish."
                } else {
                    "Wait for the Google sign-in link before you send a code."
                },
            ));
        };
        let code = response["values"][CODE_FIELD].as_str().unwrap_or_default();
        let code = (interaction_id == flow.id && response["type"] == "credentials")
            .then(|| profile::login_response(pending, code))
            .flatten()
            .ok_or_else(|| {
                setup(
                    "respond",
                    "Paste the code from the Antigravity page, or that page's full URL.",
                )
            })?;
        flow.answered = true;
        if let Some(submit) = flow.submit.take() {
            let _ = submit.send(code);
        }
        Ok(self.verifying(&mut inner))
    }

    fn stop_flow(&self, flow_id: &str, phase: &str, message: &str) {
        let mut inner = lock(&self.inner);
        let Some(flow) = inner.flow.take_if(|flow| flow.id == flow_id) else {
            return;
        };
        inner.operation = Operation::Cancel;
        self.patch(
            &mut inner,
            json!({"phase": phase, "authorizationUrl": null, "expiresAt": null,
                "message": message}),
        );
        for task in flow.tasks {
            task.abort();
        }
        inner.operation = Operation::Idle;
    }

    pub(crate) fn cancel(&self, owner: &str, flow_id: &str) -> Result<Value, SetupError> {
        Self::require(&mut lock(&self.inner), owner, flow_id, "cancel")?;
        self.stop_flow(flow_id, "cancelled", "Google sign-in was cancelled.");
        Ok(lock(&self.inner).shown.state.clone())
    }

    pub(crate) async fn logout(&self, stop: StopSessions) -> Result<Value, SetupError> {
        let gone = || setup("logout", "Antigravity sign-out failed. Try again.");
        let instance = self.me.upgrade().ok_or_else(gone)?;
        {
            let mut inner = lock(&self.inner);
            if !matches!(inner.operation, Operation::Idle | Operation::Auth) {
                return Err(setup("logout", "Antigravity setup is already stopping."));
            }
            inner.operation = Operation::Logout;
            if let Some(flow) = inner.flow.take() {
                self.patch(
                    &mut inner,
                    json!({"phase": "cancelled", "authorizationUrl": null, "expiresAt": null,
                        "message": "Google sign-in was cancelled by sign-out."}),
                );
                for task in flow.tasks {
                    task.abort();
                }
            }
        }
        // It goes on when the client that asked leaves.
        let worker = tokio::spawn(async move {
            let sign_in = &instance.sign_in;
            let limit = Duration::from_secs(90);
            let result = tokio::time::timeout(limit, sign_in.run_logout(&instance, stop)).await;
            let result = result.unwrap_or_else(|_| {
                Err(StartError::setup(
                    "logout",
                    "Antigravity sign-out timed out.",
                ))
            });
            let mut inner = lock(&sign_in.inner);
            if inner.operation == Operation::Logout {
                inner.operation = Operation::Idle;
            }
            let mut state = Self::empty(&sign_in.instance_id);
            if result.is_err() {
                state["phase"] = json!("failed");
            }
            state["message"] = json!(if result.is_ok() {
                "Signed out of Google."
            } else {
                "Antigravity sign-out failed. Try again."
            });
            inner.shown.by_code = false;
            sign_in.show(&mut inner, None, state.clone());
            result.map(|()| state)
        });
        match worker.await {
            Ok(Ok(state)) => Ok(state),
            Ok(Err(StartError::Setup(error))) => Err(error),
            _ => Err(gone()),
        }
    }

    async fn run_logout(
        &self,
        instance: &Arc<Instance>,
        stop: StopSessions,
    ) -> Result<(), StartError> {
        let stopped = stop.await;
        let _ = self.stops.send(());
        stopped.map_err(StartError::Setup)?;
        let mut session =
            Helper::launch(instance, "t3-antigravity-setup-", NO_FOLDER, None).await?;
        session.initialize(instance).await?;
        if session.initialize["agentCapabilities"]["auth"]["logout"].is_null() {
            return Err(StartError::setup(
                "logout",
                "This Antigravity version does not support sign-out. Update the provider.",
            ));
        }
        session
            .client
            .request_extension("logout", json!({}))
            .await
            .map_err(|error| StartError::Acp {
                method: "logout",
                error,
            })?;
        instance.signed_out();
        session.close().await;
        Ok(())
    }

    /// `onSignedInElsewhere`: a session started, so an earlier failure says nothing any more.
    pub(crate) fn signed_in_elsewhere(&self) {
        let mut inner = lock(&self.inner);
        let is_over = matches!(
            inner.shown.state["phase"].as_str(),
            Some("failed" | "cancelled")
        );
        if inner.flow.is_none() && inner.operation == Operation::Idle && is_over {
            inner.shown.by_code = false;
            let empty = Self::empty(&self.instance_id);
            self.show(&mut inner, None, empty);
        }
    }

    pub(crate) fn subscribe(&self, owner: &str) -> mpsc::Receiver<Vec<Value>> {
        let (tx, rx) = mpsc::channel(64);
        let mut shown = self.shown.subscribe();
        let owner = owner.to_owned();
        tokio::spawn(async move {
            loop {
                let state = view(&shown.borrow_and_update().clone(), &owner);
                if tx.send(vec![state]).await.is_err() {
                    return;
                }
                tokio::select! {
                    changed = shown.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                    () = tx.closed() => return,
                }
            }
        });
        rx
    }

    /// The instance was rebuilt or removed.
    pub(crate) fn close(&self) {
        let mut inner = lock(&self.inner);
        inner.operation = Operation::Closed;
        for task in inner.flow.take().into_iter().flat_map(|flow| flow.tasks) {
            task.abort();
        }
        let _ = self.stops.send(());
    }
}

/// `visibleSnapshot`, with what the client can do about it.
fn view(shown: &Shown, owner: &str) -> Value {
    let mut state = shown.state.clone();
    if shown.owner.as_deref().is_some_and(|own| own != owner) {
        let is_busy = matches!(
            state["phase"].as_str(),
            Some("starting" | "waiting" | "verifying")
        );
        for key in ["flowId", "authorizationUrl", "expiresAt"] {
            state[key] = Value::Null;
        }
        if is_busy {
            state["message"] = json!("Sign-in is in progress in another client.");
        }
    }
    let interaction = match (state["authorizationUrl"].as_str(), state["flowId"].as_str()) {
        (Some(_), Some(id)) if state["phase"] == "waiting" && shown.by_code => {
            json!({"type": "credentials", "id": id, "fields": [{"name": CODE_FIELD,
                "label": "Code from the Antigravity page", "secret": false}]})
        }
        (Some(url), Some(id)) if state["phase"] == "waiting" => {
            json!({"type": "browser", "id": id, "url": url, "requiresConsent": false,
                "acceptsCallback": true})
        }
        _ => Value::Null,
    };
    state["credentialOwner"] = json!("provider");
    state["interaction"] = interaction;
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_answer_to_this_sign_in_is_forwarded() {
        let pending = Authorization {
            url: String::new(),
            redirect: "http://127.0.0.1:4100/".into(),
            state: "s1".into(),
        };
        let is_ok = |url: &str| callback(&pending, url).is_ok();
        assert!(is_ok(
            "http://127.0.0.1:4100/?state=s1&code=c&iss=https://accounts.google.com"
        ));
        assert!(is_ok("http://127.0.0.1:4100/?state=s1&error=access_denied"));
        assert!(!is_ok("http://127.0.0.1:4101/?state=s1&code=c"));
        assert!(!is_ok("http://localhost:4100/?state=s1&code=c"));
        assert!(!is_ok("http://127.0.0.1:4100/?state=s2&code=c"));
        assert!(!is_ok("http://127.0.0.1:4100/?state=s1&code=c&error=e"));
        assert!(!is_ok(
            "http://127.0.0.1:4100/?state=s1&code=c&iss=https://evil.example"
        ));
    }
}
