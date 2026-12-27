//! One `agy acp` process, from its launch to its session (`makeRuntime` of
//! `AntigravityDriver.ts` over `makeAntigravityAcpRuntime`).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::acp::{AcpClient, AcpError, Inbound, Seen, Spawn, Watch};
use super::super::acp_flavor::{self, Configurer};
use super::super::auth_flow::SetupError;
use super::install::Lease;
use super::profile::{self, Authorization, Env, Profile};
use super::runtime::Instance;
use super::{card, profile_mcp, session_files};
use crate::agent_scope::{self, Agent};

/// `startupRequestTimeout`.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);

/// Why an agent or its session did not start.
#[derive(Debug)]
pub(crate) enum StartError {
    /// `ProviderSetupError`: its text is T3's own, and shown as it is.
    Setup(SetupError),
    /// The process ended: ` with code 1`, or empty.
    Exited(String),
    Acp {
        method: &'static str,
        error: AcpError,
    },
}

impl StartError {
    pub(super) fn setup(operation: &str, detail: impl Into<String>) -> Self {
        Self::Setup(SetupError::new(operation, detail))
    }

    /// `AcpTransportError`.
    pub(super) fn transport(method: &'static str, message: impl Into<String>) -> Self {
        let error = AcpError::Rpc {
            code: 0,
            message: message.into(),
            data: Value::Null,
        };
        Self::Acp { method, error }
    }

    pub(super) fn wants_sign_in(&self) -> bool {
        matches!(self, Self::Acp { error, .. } if profile::wants_sign_in(error))
    }
}

/// Takes the Google link an agent wants opened; without one the agent may not ask for it.
pub(super) type LinkSink = Arc<dyn Fn(Authorization) + Send + Sync>;

pub(crate) struct Launch<'a> {
    pub cwd: &'a Path,
    /// The thread's variables, for the agent's shell.
    pub env: Option<&'a [(String, String)]>,
    /// Keep a log when the profile has MCP servers of its own, to learn when they are up.
    pub logs: bool,
}

/// What goes with a running agent.
pub(crate) struct Held {
    lease: Lease,
    /// The MCP servers the profile's own config loads; agy keeps a session's as `<name>_<hash>`.
    pub profile_mcp: Vec<String>,
    pub log_file: Option<PathBuf>,
    attempt: Option<super::runtime::Attempt>,
}

pub(crate) struct Launched {
    pub client: Arc<AcpClient>,
    pub inbound: mpsc::UnboundedReceiver<Inbound>,
    pub held: Held,
}

fn watch(on_link: Option<LinkSink>) -> Watch {
    Arc::new(move |line, _| {
        let Some(link) = profile::printed_link(line) else {
            return Seen::Pass;
        };
        match &on_link {
            Some(on_link) => {
                on_link(link);
                Seen::Taken
            }
            None => Seen::SignIn,
        }
    })
}

/// A request that must be answered in time while an agent starts.
async fn ask(
    client: &AcpClient,
    method: &'static str,
    params: Value,
    limit: Option<Duration>,
) -> Result<Value, StartError> {
    let answered = client.request(method, params);
    let answer = match limit {
        None => answered.await,
        Some(limit) => tokio::time::timeout(limit, answered).await.map_err(|_| {
            StartError::transport(
                method,
                format!("{method} timed out waiting for RPC response"),
            )
        })?,
    };
    match answer {
        Err(AcpError::Closed) => {
            client.exit_reason().await;
            Err(StartError::Exited(client.exit_status()))
        }
        answer => answer.map_err(|error| StartError::Acp { method, error }),
    }
}

/// `initialize` of a session nobody answers for: a check, a sign-in or a text helper.
fn helper_params() -> Value {
    acp_flavor::initialize_params(
        json!({"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false,
            "session": {"notices": {}, "compaction": {}}}),
        super::client_info(),
    )
}

impl Instance {
    pub(super) async fn prepared(&self) -> Result<(Lease, Profile, Vec<String>), StartError> {
        if let Some(issue) = self.auth.issue() {
            return Err(StartError::setup("configure", issue));
        }
        let lease = self
            .installation
            .acquire(&self.binary, &self.env)
            .await
            .map_err(|error| StartError::setup("resolve", error.detail))?;
        let (folder, auth, home) = (
            self.profile.clone(),
            self.auth.clone(),
            self.user_home.clone(),
        );
        let prepare = move || {
            let profile = Profile::prepare(&folder, &auth, &home)?;
            Ok((profile, profile_mcp::names(&folder)))
        };
        let (profile, names) = tokio::task::spawn_blocking(prepare)
            .await
            .unwrap_or_else(|_| Err("The Antigravity profile could not be prepared.".to_owned()))
            .map_err(|detail| StartError::transport("", detail))?;
        Ok((lease, profile, names))
    }

    pub(crate) async fn launch(
        &self,
        launch: &Launch<'_>,
        on_link: Option<LinkSink>,
    ) -> Result<Launched, StartError> {
        let (lease, profile, profile_mcp) = self.prepared().await?;
        let log_file = (launch.logs && !profile_mcp.is_empty())
            .then(|| {
                let folder = self.profile.join("antigravity-acp").join("log");
                std::fs::create_dir_all(&folder).ok()?;
                Some(folder.join(format!("acp-server-t3-{}.log", uuid::Uuid::new_v4())))
            })
            .flatten();
        let mut base: Env = self.env.clone();
        base.extend(launch.env.into_iter().flatten().cloned());
        // A launcher can pick another runtime by the thread's variables.
        let tells_version = lease.executable.version.is_none() && launch.env.is_none();
        let attempt = tells_version.then(|| self.attempt(&lease.executable.path));
        let (client, inbound) = AcpClient::spawn_with(&Spawn {
            command: &lease.executable.path,
            args: &profile.args(log_file.as_deref()),
            cwd: launch.cwd,
            env: profile.env(&base, &self.auth),
            env_remove: Vec::new(),
            clean_env: true,
            watch: Some(watch(on_link)),
            jsonrpc_member: true,
            log_label: "antigravity",
            agent: Some(Agent {
                thread_id: launch.env.and_then(agent_scope::thread_in),
                ..Agent::named("acp")
            }),
        })
        .await
        .map_err(|error| StartError::Acp { method: "", error })?;
        Ok(Launched {
            client,
            inbound,
            held: Held {
                lease,
                profile_mcp,
                log_file,
                attempt,
            },
        })
    }

    /// `initialize`, and the refusal of a runtime this release does not work with.
    pub(crate) async fn handshake(
        &self,
        client: &AcpClient,
        held: &Held,
        params: Value,
    ) -> Result<Value, StartError> {
        let initialize = ask(client, "initialize", params, Some(STARTUP_TIMEOUT)).await?;
        if let Some(version) = initialize["agentInfo"]["version"]
            .as_str()
            .filter(|version| !version.is_empty())
        {
            let refused = self.incompatibility(&held.lease.executable, version);
            if let Some(attempt) = &held.attempt {
                self.settle(attempt, version, refused.is_some());
            }
            if let Some(refused) = refused {
                return Err(StartError::setup("runtime", refused));
            }
        }
        Ok(initialize)
    }

    /// The configured method is right even when agy does not list it: it takes API keys and Agent
    /// Platform without naming them.
    pub(crate) async fn authenticate(&self, client: &AcpClient) -> Result<(), StartError> {
        let params = json!({"methodId": self.auth.method});
        ask(client, "authenticate", params, None).await.map(drop)
    }

    /// `session/new` or `session/resume`, signed in once more when the agent asks for it.
    pub(crate) async fn session(
        &self,
        client: &AcpClient,
        initialize: &Value,
        method: &'static str,
        params: Value,
    ) -> Result<Value, StartError> {
        match ask(client, method, params.clone(), Some(STARTUP_TIMEOUT)).await {
            Err(StartError::Acp {
                error: AcpError::Rpc { code: -32000, .. },
                ..
            }) => {}
            answer => return answer,
        }
        let listed = initialize["authMethods"].as_array();
        if let Some(listed) = listed {
            let Some(own) = listed.iter().find(|own| own["id"] == self.auth.method) else {
                return Err(StartError::transport(
                    "authenticate",
                    format!(
                        "ACP agent did not advertise configured authentication method \"{}\"",
                        self.auth.method
                    ),
                ));
            };
            if let Some(kind) = own["type"].as_str().filter(|kind| *kind != "agent") {
                return Err(StartError::transport(
                    "authenticate",
                    format!(
                        "ACP authentication method \"{}\" requires {kind} authentication, which cannot run inside a headless provider session",
                        self.auth.method
                    ),
                ));
            }
        }
        self.authenticate(client).await?;
        ask(client, method, params, Some(STARTUP_TIMEOUT)).await
    }

    /// A start that ended on a missing sign-in signs the card out, unless it was the sign-in.
    pub(crate) fn note_start<T>(&self, started: &Result<T, StartError>) {
        if started.as_ref().is_err_and(StartError::wants_sign_in) {
            self.signed_out();
        }
    }

    /// `antigravityModelOptions` in turn, as only the selected model tells its thinking levels.
    /// Ends with the model the session started with.
    async fn learn_thinking(&self, session: &Helper) {
        let configurer = session.configurer();
        let options = super::super::lock(&session.client.config)
            .config_options
            .clone();
        let model = options.iter().find(|option| option["id"] == "model");
        let Some(current) = model.and_then(|model| model["currentValue"].as_str()) else {
            return;
        };
        let listed = card::select_options(model.unwrap_or(&Value::Null));
        let others: Vec<&str> = listed
            .iter()
            .filter_map(|option| option["value"].as_str())
            .filter(|value| *value != current)
            .collect();
        if others.is_empty() {
            return;
        }
        for model in others.into_iter().chain([current]) {
            if configurer
                .set_option("model", json!(model), false)
                .await
                .is_ok()
            {
                let options = super::super::lock(&session.client.config)
                    .config_options
                    .clone();
                self.models_changed(&options, card::Seen::Fresh);
            }
        }
    }

    /// `publishCatalog`: a new session's account, models with their thinking levels, and commands.
    pub(super) async fn publish_catalog(self: &Arc<Self>, session: &mut Helper) {
        self.session_started(&session.initialize, &session.setup, None, card::Seen::Fresh)
            .await;
        self.sign_in.signed_in_elsewhere();
        let Some(mut inbound) = session.inbound.take() else {
            return;
        };
        let read = async {
            while let Some(message) = inbound.recv().await {
                match message {
                    Inbound::CaughtUp(reached) => {
                        let _ = reached.send(());
                    }
                    Inbound::Request { id, method, .. } => {
                        super::super::refuse_method(&session.client, id, &method).await;
                    }
                    Inbound::Notification { params, .. } => {
                        let update = &params["update"];
                        if update["sessionUpdate"] == "available_commands_update" {
                            self.commands_changed(&update["availableCommands"], None);
                        }
                    }
                    Inbound::Response { .. } => {}
                    Inbound::Exited => break,
                }
            }
        };
        let learn = async {
            self.learn_thinking(session).await;
            session.client.caught_up().await;
        };
        tokio::select! {
            () = learn => {}
            () = read => {}
        }
    }
}

/// A session T3 opens to ask something, in a folder of its own; dropping it stops the agent and
/// removes what it kept.
pub(super) struct Helper {
    pub client: Arc<AcpClient>,
    pub inbound: Option<mpsc::UnboundedReceiver<Inbound>>,
    pub initialize: Value,
    pub setup: Value,
    pub id: String,
    held: Option<Held>,
    folder: Option<tempfile::TempDir>,
    profile: PathBuf,
}

impl Helper {
    /// Launches the agent. `prefix` names its folder; `no_folder` is what fails without one.
    pub(super) async fn launch(
        instance: &Instance,
        prefix: &str,
        no_folder: &str,
        on_link: Option<LinkSink>,
    ) -> Result<Self, StartError> {
        let folder = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir()
            .map_err(|_| StartError::setup("start", no_folder))?;
        let launch = Launch {
            cwd: folder.path(),
            env: None,
            logs: false,
        };
        let launched = instance.launch(&launch, on_link).await?;
        Ok(Self {
            client: launched.client,
            inbound: Some(launched.inbound),
            initialize: Value::Null,
            setup: Value::Null,
            id: String::new(),
            held: Some(launched.held),
            folder: Some(folder),
            profile: instance.profile.clone(),
        })
    }

    pub(super) fn cwd(&self) -> &Path {
        self.folder
            .as_ref()
            .map_or(Path::new("/"), |folder| folder.path())
    }

    pub(super) async fn initialize(&mut self, instance: &Instance) -> Result<(), StartError> {
        if let Some(held) = &self.held {
            self.initialize = instance
                .handshake(&self.client, held, helper_params())
                .await?;
        }
        Ok(())
    }

    /// Signs in and opens the session, after [`Self::initialize`].
    pub(super) async fn open(&mut self, instance: &Instance) -> Result<(), StartError> {
        instance.authenticate(&self.client).await?;
        let params = json!({"cwd": self.cwd().display().to_string(), "mcpServers": []});
        let opened = instance.session(&self.client, &self.initialize, "session/new", params);
        self.setup = opened.await?;
        self.id = self.setup["sessionId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        Ok(())
    }

    /// The whole start of a helper that asks for no sign-in.
    pub(super) async fn start(
        instance: &Instance,
        prefix: &str,
        no_folder: &str,
    ) -> Result<Self, StartError> {
        let started = async {
            let mut helper = Self::launch(instance, prefix, no_folder, None).await?;
            helper.initialize(instance).await?;
            helper.open(instance).await?;
            Ok(helper)
        };
        let started = started.await;
        instance.note_start(&started);
        started
    }

    pub(super) fn configurer(&self) -> Configurer<'_> {
        Configurer {
            client: &self.client,
            session_id: &self.id,
            state: &self.client.config,
            cwd: "",
        }
    }

    /// Stops the agent and removes its files, also when the caller gives up waiting.
    pub(super) fn close(&mut self) -> impl Future<Output = ()> + Send + use<> {
        let (folder, held) = (self.folder.take(), self.held.take());
        let (client, id) = (self.client.clone(), std::mem::take(&mut self.id));
        let profile = self.profile.clone();
        let closing = folder.map(|folder| {
            tokio::spawn(async move {
                client.kill().await;
                drop(held);
                let clean = move || {
                    session_files::remove(&profile, &id, folder.path());
                    drop(folder);
                };
                let _ = tokio::task::spawn_blocking(clean).await;
            })
        });
        async move {
            if let Some(closing) = closing {
                let _ = closing.await;
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        drop(self.close());
    }
}

/// `codeLogin`: `agy acp … --login`, which prints a link and reads the code Google's page shows.
/// The ACP process does not use T3's browser helper when it signs in by itself.
pub(super) async fn code_login(
    instance: &Instance,
    on_link: impl Fn(&str) -> Result<(), StartError>,
    code: tokio::sync::oneshot::Receiver<String>,
) -> Result<(), StartError> {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    let failed = |detail: &str| StartError::setup("start", detail);
    let folder = tempfile::Builder::new()
        .prefix("t3-antigravity-login-")
        .tempdir()
        .map_err(|_| failed("Could not create an Antigravity setup workspace."))?;
    let (lease, profile, _) = instance.prepared().await?;
    // Without a display it prints the link only, instead of opening a browser on this machine.
    let env = profile.env(&instance.env, &instance.auth).into_iter();
    let env = env.filter(|(name, _)| name != "DISPLAY" && name != "WAYLAND_DISPLAY");
    let mut command = tokio::process::Command::new(&lease.executable.path);
    command
        .args(profile.args(None))
        .arg("--login")
        .current_dir(folder.path())
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = super::super::child::GroupChild::spawn(&mut command)
        .map_err(|_| failed("Could not start Antigravity sign-in."))?;
    let (stdin, stdout, stderr) = {
        let child = child.inner();
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    };
    let (Some(mut stdin), Some(stdout), Some(mut stderr)) = (stdin, stdout, stderr) else {
        return Err(failed("Could not start Antigravity sign-in."));
    };
    let answer = async {
        if let Ok(code) = code.await {
            let _ = stdin.write_all(format!("{code}\n").as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        std::future::pending::<()>().await;
    };
    let drain = async {
        let mut ignored = [0; 4096];
        while stderr.read(&mut ignored).await.is_ok_and(|read| read > 0) {}
        std::future::pending::<()>().await;
    };
    let links = async {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let line = line.trim();
            if line.starts_with("https://accounts.google.com/") {
                on_link(line)
                    .map_err(|_| failed("Antigravity returned an invalid Google sign-in link."))?;
            }
        }
        Ok(())
    };
    let read = tokio::select! {
        read = links => read,
        () = answer => Ok(()),
        () = drain => Ok(()),
    };
    if let Err(error) = read {
        child.kill().await;
        return Err(error);
    }
    match child.inner().wait().await {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err(failed(
            "Antigravity could not finish Google sign-in. Start sign-in again.",
        )),
        Err(_) => Err(failed("Antigravity sign-in stopped unexpectedly.")),
    }
}
