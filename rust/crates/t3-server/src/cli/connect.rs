//! `t3 connect` sub-commands (`cli/connect.ts`). `t3 connect` itself is `t3 up --connect`.

use std::cell::RefCell;
use std::io::IsTerminal as _;
use std::net::SocketAddr;
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};

use crate::cloud::cli_token::{DevicePrompt, Login, TokenError};
use crate::cloud::config::{self, LinkMode};
use crate::cloud::host_request::{self, Host, HostRequestError};
use crate::cloud::public_config;
use crate::cloud::relay::{self, RelayError};
use crate::cloud::{Connect, ConnectError, reachability};
use crate::host::relay_client::{CLOUDFLARED_VERSION, Client, InstallError, Status};
use crate::orchestration::ids::enc;

use super::connect_request;
use super::home::{self, Home};
use super::invocation::host_cli_hint;
use super::parser::Args;
use super::prompt::{self, confirm};
use super::running_server::{ServerClient, live_runtime_state, runtime_state};
use super::{Failure, Outcome, up};

const LIVE_UNLINK_TIMEOUT: Duration = Duration::from_secs(5);
/// One check probes the endpoint, the tunnel's edge and Tailscale, each with its own timeout.
const LIVE_CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const REACHABILITY_WAIT: Duration = Duration::from_secs(60);
const REACHABILITY_RETRY: Duration = Duration::from_secs(5);

/// A home and its T3 Connect, for a command.
pub(super) struct Cloud {
    pub home: Home,
    pub connect: Connect,
    environment_id: String,
}

fn secret_failed(error: std::io::Error) -> Failure {
    Failure::error("SecretStoreError", error)
}

impl From<TokenError> for Failure {
    fn from(error: TokenError) -> Self {
        let tag = match error {
            TokenError::Quit => return Self::Exit(130),
            TokenError::Removal => "CloudCliCredentialRemovalError",
            TokenError::Refresh { .. } => "CloudCliCredentialRefreshError",
            TokenError::Read => "CloudCliCredentialReadError",
            TokenError::Authorization { .. } => "CloudCliAuthorizationError",
            TokenError::Timeout { .. } => "CloudCliAuthorizationTimeoutError",
            TokenError::Denied => "CloudCliAuthorizationDeniedError",
        };
        match error.cause() {
            Some(cause) => Self::error(tag, format!("{error} {{\n  [cause]: {cause}\n}}")),
            None => Self::error(tag, error),
        }
    }
}

impl From<InstallError> for Failure {
    fn from(error: InstallError) -> Self {
        Self::error("RelayClientInstallError", error.message)
    }
}

/// A running server's part in turning T3 Connect off.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveUnlink {
    NotRunning,
    /// It was killed, which leaves its connector behind.
    Gone,
    Done,
    Failed(String),
}

enum RelayUnlink {
    NotAuthenticated,
    Revoked,
    NotLinked,
}

/// Whether a relay client gets installed, and what is said about it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Install {
    /// Asks first and names every stage.
    Ask,
    /// The user already chose T3 Connect.
    Quietly,
    Silently,
}

fn install_stage(stage: &str) -> &str {
    match stage {
        "checking" => "Checking existing installation",
        "waiting_for_lock" => "Waiting for installation lock",
        "downloading" => "Downloading",
        "verifying" => "Verifying download",
        "installing" => "Installing",
        "validating" => "Validating executable",
        "activating" => "Activating installation",
        other => other,
    }
}

fn device_prompt(prompt: &DevicePrompt) -> String {
    let minutes = (prompt.expires_in.as_secs_f64() / 60.0).round().max(1.0);
    let address = prompt.verification_uri_complete.as_ref();
    format!(
        "Sign in to T3 Connect. Open on any device:\n  {}\nCode: {}\nWaiting for approval. \
         Expires in {minutes} min. Ctrl+C cancels.",
        address.unwrap_or(&prompt.verification_uri),
        prompt.user_code
    )
}

/// No local browser could finish the sign-in inside an SSH session, and without a terminal no key
/// press could open one.
fn is_headless(flag: bool) -> bool {
    let set = |name| std::env::var(name).is_ok_and(|value| !value.is_empty());
    flag || set("SSH_CONNECTION")
        || set("SSH_TTY")
        || !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal())
}

fn connected_as(identity: Option<&str>) -> String {
    identity.map_or_else(String::new, |identity| format!(" as {identity}"))
}

impl Cloud {
    pub fn open(args: &Args) -> Result<Self, Failure> {
        let home = Home::open(home::config(args)?)?;
        let connect = Connect::new(&home.config, SocketAddr::from(([127, 0, 0, 1], 0)));
        let environment_id =
            crate::environment::load_or_create_environment_id(&home.config.state_dir)
                .map_err(|error| Failure::error("PlatformError", error))?;
        Ok(Self {
            home,
            connect,
            environment_id,
        })
    }

    /// `status`, `unlink` and `logout` do without, so that a machine can leave what the policy
    /// turned off.
    pub fn require_allowed(&self) -> Outcome {
        self.connect.check_allowed().map_err(|error| match error {
            ConnectError::Policy(message) => Failure::error("ManagedPolicyRefusedError", message),
            other => Failure::error("Error", other),
        })
    }

    /// `acquireRelayClientForLink`; `None` when the user did not want it installed.
    pub async fn relay_client(&self, install: Install) -> Result<Option<Client>, Failure> {
        let client = &self.connect.client;
        match client.resolve().await {
            Status::Available(client) => return Ok(Some(client)),
            Status::Missing if install == Install::Ask => {
                let question = format!(
                    "The T3 relay client is required for T3 Connect. Download and install version {CLOUDFLARED_VERSION}?"
                );
                if !confirm(&question, false).ok_or(Failure::Exit(130))? {
                    return Ok(None);
                }
            }
            _ => {}
        }
        let report = |stage: &'static str| match install {
            Install::Ask => println!("Relay client: {}...", install_stage(stage)),
            Install::Quietly if stage == "downloading" => {
                println!("Installing the T3 Connect relay client...");
            }
            _ => {}
        };
        Ok(Some(client.install(&report).await?))
    }

    /// `authorizeCli`: who the stored or new sign-in belongs to, when it says.
    async fn authorize(&self, headless: bool) -> Result<Option<String>, Failure> {
        let tokens = &self.connect.tokens;
        if !is_headless(headless) {
            let reader = RefCell::new(None);
            let login = tokens
                .get(
                    |prompt| println!("{prompt}"),
                    crate::startup::launch_browser,
                    || {
                        let (actions, thread) = prompt::login_actions();
                        reader.replace(Some(thread));
                        actions
                    },
                )
                .await;
            // It puts the terminal back as it was.
            if let Some(thread) = reader.take() {
                let _ = thread.join();
            }
            if let Login::Authorized(token) = login? {
                return Ok(token.identity);
            }
        }
        match tokens.existing().await {
            Ok(Some(token)) => return Ok(token.identity),
            Ok(None) => {}
            Err(TokenError::Refresh { .. }) => {
                println!("T3 Connect sign-in expired. Sign in again.");
            }
            Err(error) => return Err(error.into()),
        }
        let token = tokens
            .device_login(|prompt| println!("{}", device_prompt(prompt)))
            .await?;
        tokens.store(&token).await?;
        Ok(token.identity)
    }

    /// `linkEnvironmentForConnect`: the identity, or `None` when the user left it.
    pub async fn link(
        &self,
        headless: bool,
        mode: LinkMode,
        install: Install,
    ) -> Result<Option<Option<String>>, Failure> {
        if mode == LinkMode::Managed {
            let Some(client) = self.relay_client(install).await? else {
                println!("T3 Connect setup cancelled. The relay client was not installed.");
                return Ok(None);
            };
            if install == Install::Ask {
                println!("✓ Relay client ready · cloudflared {}", client.version);
            }
        }
        let identity = self.authorize(headless).await?;
        let secrets = &self.connect.secrets;
        config::set_desired_link(secrets, Some(mode)).map_err(secret_failed)?;
        if config::drop_revoked_link(secrets).map_err(secret_failed)? {
            println!("Replacing the link T3 Connect revoked.");
        }
        if mode == LinkMode::PublishOnly {
            secrets
                .set(config::PUBLISH_AGENT_ACTIVITY, b"true")
                .map_err(secret_failed)?;
        }
        Ok(Some(identity))
    }

    /// The caller for this machine's own requests to the relay.
    pub fn host(&self) -> Result<Host<'_>, Failure> {
        Ok(Host {
            secrets: &self.connect.secrets,
            environment_id: &self.environment_id,
            key: self.connect.key().map_err(secret_failed)?,
            http: &self.connect.http,
        })
    }

    async fn unlink_live(&self) -> LiveUnlink {
        let Some(running) = runtime_state(&self.home.config.state_dir) else {
            return LiveUnlink::NotRunning;
        };
        // Another process may own the port of a killed server by now.
        if !running["pid"]
            .as_u64()
            .is_some_and(crate::ownership::is_pid_alive)
        {
            return LiveUnlink::Gone;
        }
        let origin = running["origin"].as_str().unwrap_or_default();
        let client = match ServerClient::sign_in(&self.home, origin, &["relay:write"]) {
            Ok(client) => client,
            Err(error) => return LiveUnlink::Failed(format!("{error:?}")),
        };
        let call = client.send(Method::POST, "/api/connect/unlink", None);
        match tokio::time::timeout(LIVE_UNLINK_TIMEOUT, call).await {
            Ok(Ok(_)) => LiveUnlink::Done,
            Ok(Err(error)) => LiveUnlink::Failed(super::running_server::describe(&error)),
            Err(_) => LiveUnlink::Failed("TimeoutError: Operation timed out after '5s'".into()),
        }
    }

    async fn unlink_at_relay(&self) -> Result<RelayUnlink, String> {
        let token = self.connect.tokens.existing().await;
        let Some(token) =
            token.map_err(|error| format!("CloudCliCredentialRefreshError: {error}"))?
        else {
            return Ok(RelayUnlink::NotAuthenticated);
        };
        let relay_url = public_config::relay_url().ok_or("The relay URL is not configured.")?;
        let url = format!(
            "{relay_url}/v1/client/environment-links/{}",
            enc(&self.environment_id)
        );
        let removed = relay::request(
            &self.connect.http,
            Method::DELETE,
            &url,
            Some(&token.access_token),
            None,
            relay::TIMEOUT,
            |body| body["ok"].as_bool(),
        )
        .await
        .map_err(|error: RelayError| error.logged())?;
        Ok(if removed {
            RelayUnlink::Revoked
        } else {
            RelayUnlink::NotLinked
        })
    }

    /// `disconnectCloud`; whether the running server could not take its tunnel down.
    pub async fn disconnect(&self, sign_out: bool) -> Result<bool, Failure> {
        let secrets = &self.connect.secrets;
        config::set_desired_link(secrets, None).map_err(secret_failed)?;
        // First and under its lock, so that the server cannot bring an open request about after
        // it has unlinked.
        let request = {
            let _one = host_request::lock(secrets).await.map_err(secret_failed)?;
            host_request::remove_locked(secrets).map_err(secret_failed)?
        };
        if let Some(request) = request.filter(host_request::HostRequest::is_active) {
            let host = self.host()?;
            let _ = tokio::time::timeout(Duration::from_secs(5), host.cancel(&request)).await;
        }
        let live = self.unlink_live().await;
        let relay = self.unlink_at_relay().await;
        config::remove_link(secrets).map_err(secret_failed)?;
        if sign_out {
            self.connect.tokens.clear().await?;
        }
        report_disconnect(&live, &relay, sign_out);
        if sign_out {
            println!(
                "Signed out of T3 Connect locally.\nThe background service is managed separately with `t3 service`."
            );
        }
        Ok(matches!(live, LiveUnlink::Failed(_)))
    }

    /// Asks the running server to check T3 Connect now; `None` when none answers.
    async fn check_live(&self) -> Option<Value> {
        let running = live_runtime_state(&self.home.config.state_dir)?;
        let origin = running["origin"].as_str()?;
        let client = ServerClient::sign_in(&self.home, origin, &["relay:read"]).ok()?;
        let call = client.send(Method::POST, "/api/connect/reachability", None);
        let answer = tokio::time::timeout(LIVE_CHECK_TIMEOUT, call).await;
        answer.ok()?.ok()
    }

    /// `waitForReachability`: fails the setup when other devices cannot reach the server it just
    /// started, instead of leaving it looking right.
    pub async fn wait_for_reachability(&self) -> Outcome {
        println!("Checking T3 Connect...");
        let deadline = tokio::time::Instant::now() + REACHABILITY_WAIT;
        let mut last = None;
        loop {
            last = self.check_live().await.or(last);
            if last
                .as_ref()
                .is_some_and(|last| last["status"] == "reachable")
            {
                println!("✓ T3 Connect is reachable.");
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(REACHABILITY_RETRY).await;
        }
        let problem = last.as_ref().map_or_else(
            || {
                "✕ Could not check T3 Connect\n  The T3 server on this machine did not answer.\n  Fix: run `t3 service status`, then `t3 connect status`.".to_owned()
            },
            reachability::format_failure,
        );
        eprintln!("{}", alert_box(&problem));
        Err(Failure::Exit(1))
    }
}

fn alert_box(text: &str) -> String {
    let width = |line: &str| line.encode_utf16().count();
    let widest = text.split('\n').map(width).max().unwrap_or(0);
    let color =
        std::io::stdout().is_terminal() && std::env::var("NO_COLOR").unwrap_or_default().is_empty();
    let bar = "─".repeat(widest + 2);
    std::iter::once(format!("┌{bar}┐"))
        .chain(text.split('\n').map(|line| {
            let padding = " ".repeat(widest - width(line));
            format!("│ {line}{padding} │")
        }))
        .chain([format!("└{bar}┘")])
        .map(|line| {
            if color {
                format!("\x1b[1;31m{line}\x1b[0m")
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `reportCloudDisconnectResults`: without a sign-in, or when the relay fails, the relay keeps its
/// record of this environment, so those outcomes say where to remove it.
fn report_disconnect(live: &LiveUnlink, relay: &Result<RelayUnlink, String>, sign_out: bool) {
    let failed = |operation: &str, cause: &str| {
        // As `util.inspect` quotes a string.
        let quote = if cause.contains('\'') { '"' } else { '\'' };
        super::warn(&format!(
            "T3 Connect disconnect operation failed. {{\n  operation: '{operation}',\n  clearAuthorization: {sign_out},\n  cause: {quote}{cause}{quote}\n}}"
        ));
    };
    if let LiveUnlink::Failed(cause) = live {
        failed("live-server-unlink", cause);
        eprintln!(
            "T3 Connect is disabled, but the running server could not stop its tunnel.\nRestart that server to stop the connector."
        );
    } else {
        println!("T3 Connect is disabled locally.");
        if *live == LiveUnlink::Gone {
            eprintln!(
                "The server that ran T3 Connect is gone, but its cloudflared process may still be running.\nStop that process if it is."
            );
        }
    }
    match relay {
        Err(cause) => {
            failed("relay-environment-unlink", cause);
            eprintln!(
                "{}",
                if sign_out {
                    "Could not revoke the relay-side environment record before signing out.\nThe stored CLI authorization was still removed locally."
                } else {
                    "Could not revoke the relay-side environment record yet.\nRun `t3 connect unlink` again when the relay is reachable, or deregister it from the T3 Connect page of your T3 account."
                }
            );
        }
        Ok(RelayUnlink::NotAuthenticated) => eprintln!(
            "The relay-side environment record was not revoked.\nDeregister it from the T3 Connect page of your T3 account, or run `t3 connect login` and retry."
        ),
        Ok(RelayUnlink::Revoked) => println!("Revoked the relay-side environment record."),
        Ok(RelayUnlink::NotLinked) => {}
    }
}

async fn login(cloud: &Cloud, args: &Args) -> Outcome {
    cloud.require_allowed()?;
    println!("T3 Connect\n");
    let identity = cloud.authorize(args.flag("headless")).await?;
    println!("✓ Signed in{}", connected_as(identity.as_deref()));
    Ok(())
}

async fn link(cloud: &Cloud, args: &Args) -> Outcome {
    cloud.require_allowed()?;
    println!("T3 Connect\n");
    let publish_only = args.flag("publish-only");
    let mode = if publish_only {
        LinkMode::PublishOnly
    } else {
        LinkMode::Managed
    };
    let linked = cloud
        .link(args.flag("headless"), mode, Install::Ask)
        .await?;
    let Some(identity) = linked else {
        return Ok(());
    };
    let base_dir = args.text("base-dir");
    let purpose = if publish_only {
        "publish agent activity (no managed tunnel)"
    } else {
        "make this machine reachable"
    };
    let next = if live_runtime_state(&cloud.home.config.state_dir).is_some() {
        let restart = host_cli_hint("service restart", base_dir, &[]);
        format!(
            "A T3 Code server is already running. Restart it to {purpose}: run `{restart}` for the background service, or stop the server and start it again."
        )
    } else if publish_only {
        format!("Start T3 to {purpose}.")
    } else {
        let serve = host_cli_hint("serve", base_dir, &[]);
        format!("Start the server with `{serve}` to {purpose}.")
    };
    let identity = connected_as(identity.as_deref());
    println!("✓ Authorized{identity}\n\nNext\n  {next}");
    Ok(())
}

async fn publish(cloud: &Cloud, args: &Args) -> Outcome {
    let secrets = &cloud.connect.secrets;
    let enabled = !args.flag("disable");
    if enabled {
        cloud.require_allowed()?;
    }
    let value: &[u8] = if enabled { b"true" } else { b"false" };
    secrets
        .set(config::PUBLISH_AGENT_ACTIVITY, value)
        .map_err(secret_failed)?;
    let linked = secrets
        .get(config::LINKED_USER_ID)
        .map_err(secret_failed)?
        .is_some();
    let desired = config::desired_link(secrets).map_err(secret_failed)?;
    if !enabled {
        // The next start would otherwise make a link that only publishes. A managed one also
        // carries the tunnel, so it stays.
        if !linked && desired == Some(LinkMode::PublishOnly) {
            config::set_desired_link(secrets, None).map_err(secret_failed)?;
            println!("Cancelled the pending publish-only T3 Connect link.");
        }
        println!("Publishing agent activity disabled.");
        return Ok(());
    }
    println!("Publishing agent activity enabled.");
    if linked {
        return Ok(());
    }
    if !cloud.connect.tokens.has_credential().await? {
        let login = host_cli_hint("connect login", args.text("base-dir"), &[]);
        println!("Run `{login}` first so this environment can be authorized to publish.");
        return Ok(());
    }
    if desired.is_some() {
        println!(
            "A T3 Connect link is already pending. Start T3 to finish provisioning it; publishing starts once it links."
        );
        return Ok(());
    }
    config::set_desired_link(secrets, Some(LinkMode::PublishOnly)).map_err(secret_failed)?;
    println!(
        "Restart T3 to finish authorizing this environment to publish (no managed tunnel is created)."
    );
    Ok(())
}

struct Overview {
    desired: bool,
    authenticated: bool,
    linked: bool,
    revoked: bool,
    user_id: Option<String>,
    relay_url: Option<String>,
    publishes: bool,
    client: Status,
    publish_only: bool,
    reachability: Option<Value>,
}

impl Overview {
    async fn read(cloud: &Cloud) -> Result<Self, Failure> {
        let secrets = &cloud.connect.secrets;
        let text = |name: &str| -> Result<Option<String>, Failure> {
            let value = secrets.get(name).map_err(secret_failed)?;
            Ok(value.map(|value| String::from_utf8_lossy(&value).into_owned()))
        };
        let wanted = config::desired_link(secrets).map_err(secret_failed)?;
        // A link made in an app stores the tunnel, but neither the wish nor a sign-in of this CLI.
        let desired = wanted.is_some() || text(config::RUNTIME_CONFIG)?.is_some();
        let authenticated = cloud.connect.tokens.has_credential().await?
            || text(config::ENVIRONMENT_CREDENTIAL)?.is_some();
        let publish_only = wanted == Some(LinkMode::PublishOnly);
        let user_id = text(config::LINKED_USER_ID)?;
        let client = cloud.connect.client.resolve().await;
        // A link that only publishes has no tunnel for other devices to reach.
        let reachability = if desired && !publish_only {
            cloud.check_live().await
        } else {
            None
        };
        Ok(Self {
            desired,
            authenticated,
            linked: user_id.is_some(),
            revoked: user_id.is_some() && text(config::LINK_REVOKED)?.is_some(),
            user_id,
            relay_url: text(config::RELAY_URL)?,
            publishes: text(config::PUBLISH_AGENT_ACTIVITY)?.as_deref() == Some("true"),
            client,
            publish_only,
            reachability,
        })
    }

    fn json(&self) -> Value {
        json!({
            "desired": self.desired,
            "authenticated": self.authenticated,
            "linked": self.linked,
            "revoked": self.revoked,
            "cloudUserId": self.user_id,
            "relayUrl": self.relay_url,
            "publishAgentActivity": self.publishes,
            "relayClient": self.client.encode(),
            "linkMode": if self.publish_only { "publish_only" } else { "managed" },
            "reachability": self.reachability,
        })
    }

    fn describe_client(&self) -> String {
        match &self.client {
            Status::Available(client) => {
                let source = match client.source {
                    "path" => "PATH",
                    "managed" => "managed install",
                    _ => "configured override",
                };
                format!(
                    "  Relay client: available via {source}\n    Path: {}\n    Version: {}",
                    client.path.display(),
                    client.version
                )
            }
            Status::Missing => "  Relay client: not installed".into(),
            Status::Unsupported { platform, arch } => format!(
                "  Relay client: unsupported on {platform}-{arch}\n    Managed version: {CLOUDFLARED_VERSION}"
            ),
        }
    }

    fn describe(&self, link: &str, service_status: &str) -> String {
        let publish_only = self.desired && self.publish_only;
        let exposure = match (publish_only, self.desired) {
            (true, _) => "publish-only",
            (_, true) => "enabled",
            _ => "disabled",
        };
        let provisioned = if self.revoked {
            "removed from T3 Connect"
        } else if self.linked {
            "provisioned"
        } else if self.desired && self.authenticated {
            "pending server startup"
        } else {
            "not provisioned"
        };
        let mut lines = vec![
            "T3 Connect".to_owned(),
            format!("  Exposure: {exposure}"),
            format!(
                "  Authorization: {}",
                if self.authenticated {
                    "stored credential"
                } else {
                    "missing"
                }
            ),
            format!("  Environment link: {provisioned}"),
            format!(
                "  Relay: {}",
                self.relay_url.as_deref().unwrap_or("not provisioned")
            ),
            format!(
                "  Publish agent activity: {}",
                if self.publishes {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
            self.describe_client(),
        ];
        if publish_only {
            lines.push("\nThis link only publishes agent activity. Remote access through T3 Connect is off, so other devices need their own route to this machine, such as LAN or Tailscale.".into());
        } else if self.desired {
            lines.push(match &self.reachability {
                None => format!(
                    "\nNo running server answered, so reachability was not checked. Check the background service with `{service_status}`."
                ),
                Some(result) if result["status"] == "reachable" => format!(
                    "\n✓ Other devices can reach this machine · {}",
                    reachability::format_reachable(result)
                ),
                Some(result) => format!("\n{}", reachability::format_failure(result)),
            });
        }
        // A link made in an app needs no sign-in here once it is there.
        let next = if self.desired && self.linked && !self.revoked {
            None
        } else if !self.authenticated {
            Some(format!("Run `{link}` to authorize and enable T3 Connect."))
        } else if self.revoked {
            Some(format!("Run `{link}` to link this environment again."))
        } else if !self.desired {
            Some(format!("Run `{link}` to enable T3 Connect."))
        } else if publish_only {
            Some("Start T3 to provision the environment link.".into())
        } else {
            Some("Start T3 to provision the environment link and launch its managed tunnel.".into())
        };
        lines.extend(next.map(|next| format!("\nNext: {next}")));
        lines.join("\n")
    }
}

async fn status(cloud: &Cloud, args: &Args) -> Outcome {
    let overview = Overview::read(cloud).await?;
    if args.flag("json") {
        println!("{:#}", overview.json());
        return Ok(());
    }
    let base_dir = args.text("base-dir");
    println!(
        "{}",
        overview.describe(
            &host_cli_hint("connect link", base_dir, &[]),
            &host_cli_hint("service status", base_dir, &[]),
        )
    );
    Ok(())
}

pub async fn run(path: &[&str], args: &Args) -> Outcome {
    if path.is_empty() {
        return match args.text("for") {
            Some(address) => connect_request::create(&Cloud::open(args)?, args, address).await,
            None if args.flag("json") => Err(Failure::User("--json needs --for.".into())),
            None => {
                let access = up::Access {
                    connect: Some(true),
                    lan: None,
                    yes: false,
                    headless: args.flag("headless"),
                };
                up::set_up(args, &access).await
            }
        };
    }
    let cloud = Cloud::open(args)?;
    match path {
        ["login"] => login(&cloud, args).await,
        ["link"] => link(&cloud, args).await,
        ["publish"] => publish(&cloud, args).await,
        ["status"] => status(&cloud, args).await,
        ["unlink"] => cloud.disconnect(false).await.map(drop),
        ["logout"] => cloud.disconnect(true).await.map(drop),
        ["request", "status"] => connect_request::status(&cloud, args),
        _ => connect_request::cancel(&cloud, args).await,
    }
}

impl From<HostRequestError> for Failure {
    fn from(error: HostRequestError) -> Self {
        match error {
            HostRequestError::Secret(error) => secret_failed(error),
            refused => Self::User(refused.to_string()),
        }
    }
}
