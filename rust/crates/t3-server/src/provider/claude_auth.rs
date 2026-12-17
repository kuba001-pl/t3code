//! Claude Code sign-in (`apps/server/src/provider/ClaudeAuth.ts`): the unmodified
//! `claude auth login` runs and T3 only passes claude.ai's one-time code to its stdin. T3 never
//! reads, stores or sends Claude's credentials: success is the CLI's exit code plus
//! `claude auth status`.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use super::auth_flow::{FlowCtx, SetupError, https_link};
use super::child::{GroupChild, next_line};
use super::status::Status;
use crate::orchestration::str_field;

const SIGN_IN_HOSTS: &[&str] = &["claude.ai", "claude.com", "anthropic.com"];
const STATUS_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CODE_LENGTH: usize = 4_096;
/// A Claude Code session that launched T3 exports these; a claude started with them acts as
/// part of that session (`CLAUDE_HOST_SESSION_VARIABLES`).
const HOST_SESSION_VARIABLES: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
];

pub(crate) fn methods() -> Vec<Value> {
    vec![
        json!({"id": "claudeai", "name": "Claude subscription",
            "description": "Use a Claude Pro, Max, Team, or Enterprise plan.", "type": "agent"}),
        json!({"id": "console", "name": "Anthropic Console",
            "description": "Use API usage billing from an Anthropic Console account.",
            "type": "agent"}),
        json!({"id": "sso", "name": "Single sign-on",
            "description": "Use your organization's SSO.", "type": "agent"}),
    ]
}

pub(crate) struct ClaudeAuth {
    instance_id: String,
    binary: String,
    /// Variables over the server's own (`mergeClaudeProcessEnvironment`, `makeClaudeEnvironment`).
    env: Vec<(String, String)>,
    config_dir: PathBuf,
    status: Arc<Status>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

impl ClaudeAuth {
    pub fn new(instance_id: &str, entry: &Value, status: Arc<Status>) -> Self {
        let config = &entry["config"];
        let mut config_for_launch = config.clone();
        if entry["enabled"] == false {
            config_for_launch["enabled"] = json!(false);
        }
        let launch = super::claude::launch_base(&config_for_launch);
        let mut env = vec![("CLAUDE_CODE_ENTRYPOINT".to_owned(), "t3-code".to_owned())];
        env.extend(super::acp_flavor::instance_env(entry));
        env.extend(launch.env);
        let config_dir = env
            .iter()
            .rev()
            .find(|(name, _)| name == "CLAUDE_CONFIG_DIR")
            .map(|(_, dir)| PathBuf::from(dir))
            .or_else(|| {
                std::env::var("CLAUDE_CONFIG_DIR")
                    .ok()
                    .filter(|dir| !dir.trim().is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| home().join(".claude"));
        let binary = str_field(config, "binaryPath")
            .filter(|path| !path.trim().is_empty())
            .map(super::codex::expand_home)
            .unwrap_or(launch.binary);
        Self {
            instance_id: instance_id.to_owned(),
            binary,
            env,
            config_dir,
            status,
        }
    }

    /// Instances that share one Claude config directory share one sign-in.
    pub fn credential_key(&self) -> String {
        format!("claude:{}", self.config_dir.display())
    }

    fn command(&self, args: &[&str], cwd: &std::path::Path) -> Command {
        let mut command = Command::new(&self.binary);
        command.args(args).current_dir(cwd);
        for name in HOST_SESSION_VARIABLES
            .iter()
            .copied()
            .chain(["ELECTRON_RUN_AS_NODE"])
        {
            command.env_remove(name);
        }
        command.envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        command
    }

    async fn on_changed(&self) {
        self.status.refresh_only(Some(&self.instance_id)).await;
    }

    /// A short `claude auth` command run to its end: its exit code and stdout, `None` on timeout.
    async fn run_auth_command(&self, args: &[&str]) -> Result<Option<(i32, String)>, ()> {
        let mut command = self.command(args, &home());
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = GroupChild::spawn(&mut command).map_err(|_| ())?;
        let stdout = child.inner().stdout.take();
        let stderr = child.inner().stderr.take();
        let run = async {
            let read_out = async {
                let mut text = Vec::new();
                if let Some(stdout) = stdout {
                    let _ = stdout.take(64 * 1024).read_to_end(&mut text).await;
                }
                String::from_utf8_lossy(&text).into_owned()
            };
            let drain_err = async {
                if let Some(mut stderr) = stderr {
                    let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
                }
            };
            let (text, (), status) = tokio::join!(read_out, drain_err, child.inner().wait());
            (status.ok().and_then(|s| s.code()).unwrap_or(-1), text)
        };
        Ok(tokio::time::timeout(STATUS_TIMEOUT, run).await.ok())
    }

    async fn is_signed_in(&self) -> bool {
        match self.run_auth_command(&["auth", "status", "--json"]).await {
            Ok(Some((0, stdout))) => serde_json::from_str::<Value>(&stdout)
                .ok()
                .and_then(|status| status["loggedIn"].as_bool())
                .unwrap_or(false),
            _ => false,
        }
    }

    pub async fn authenticate(&self, method_id: &str, ctx: FlowCtx) -> Result<(), SetupError> {
        let failure = |detail: &str| SetupError::new("start", detail);
        // "server": the client's browser runs on this machine, so the CLI's localhost callback
        // works. Anything else gets claude.ai's code page, and the client pastes the code back.
        let same_machine = ctx.callback_mode.as_deref() == Some("server");
        let directory = tempfile::Builder::new()
            .prefix("t3-claude-login-")
            .tempdir()
            .map_err(|_| failure("Could not prepare Claude Code sign-in."))?;
        // A helper stands in for the browser and records the link the CLI wanted to open, so no
        // browser ever opens on this machine.
        let captured = directory.path().join("url");
        let partial = directory.path().join("url.partial");
        let helper = directory.path().join("browser");
        let quote = |path: &std::path::Path| {
            format!("'{}'", path.display().to_string().replace('\'', "'\"'\"'"))
        };
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$1\" > {} && mv {} {}\n",
            quote(&partial),
            quote(&partial),
            quote(&captured)
        );
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o700)
                .open(&helper)
                .map_err(|_| failure("Could not prepare Claude Code sign-in."))?;
            std::io::Write::write_all(&mut file, script.as_bytes())
                .map_err(|_| failure("Could not prepare Claude Code sign-in."))?;
        }
        let mut command = self.command(
            &["auth", "login", &format!("--{method_id}")],
            directory.path(),
        );
        command
            .env("BROWSER", &helper)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = GroupChild::spawn(&mut command)
            .map_err(|_| failure("Could not start Claude Code sign-in."))?;
        // The CLI may save an account even when the flow is cancelled, so the provider is
        // re-probed whenever it ran.
        let change_pending = Arc::new(AtomicBool::new(true));
        {
            let pending = change_pending.clone();
            let status = self.status.clone();
            let instance_id = self.instance_id.clone();
            ctx.add_finalizer(async move {
                if pending.swap(false, Ordering::SeqCst) {
                    status.refresh_only(Some(&instance_id)).await;
                }
            });
        }
        let mut tasks = tokio::task::JoinSet::new();
        let (code_tx, mut code_rx) = mpsc::unbounded_channel::<String>();
        if let Some(mut stdin) = child.inner().stdin.take() {
            tasks.spawn(async move {
                while let Some(line) = code_rx.recv().await {
                    if stdin.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = stdin.flush().await;
                }
            });
        }
        let (printed_tx, printed_rx) = oneshot::channel::<String>();
        if let Some(stdout) = child.inner().stdout.take() {
            tasks.spawn(async move {
                let mut printed_tx = Some(printed_tx);
                let mut reader = BufReader::new(stdout);
                let mut buffer = Vec::new();
                while let Some(line) = next_line(&mut reader, &mut buffer).await {
                    if !line.trim().starts_with("https://") {
                        continue;
                    }
                    if let Some(url) = https_link(&line, SIGN_IN_HOSTS)
                        && let Some(tx) = printed_tx.take()
                    {
                        let _ = tx.send(url);
                    }
                }
            });
        }
        if let Some(mut stderr) = child.inner().stderr.take() {
            tasks.spawn(async move {
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            });
        }
        let opened = async {
            loop {
                if let Some(url) = std::fs::read_to_string(&captured)
                    .ok()
                    .and_then(|text| https_link(&text, SIGN_IN_HOSTS))
                {
                    return url;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let printed = async { printed_rx.await.ok() };
        let link = async {
            if same_machine {
                Some(opened.await)
            } else {
                printed.await
            }
        };
        let url = tokio::select! {
            url = link => url,
            _ = child.inner().wait() => None,
        };
        let Some(url) = url else {
            return Err(failure(
                "Claude Code stopped before it showed a sign-in link.",
            ));
        };
        let complete: Option<super::auth_flow::Complete> = if same_machine {
            None
        } else {
            let submitted = AtomicBool::new(false);
            let verifying = ctx.clone();
            Some(Arc::new(move |pasted: &str| {
                let code = pasted.trim();
                if submitted.load(Ordering::SeqCst) {
                    return Err(SetupError::new(
                        "complete",
                        "A code was already sent. Start sign-in again to retry.",
                    ));
                }
                if code.is_empty()
                    || code.encode_utf16().count() > MAX_CODE_LENGTH
                    || code.chars().any(char::is_whitespace)
                {
                    return Err(SetupError::new(
                        "complete",
                        "Paste the code that claude.ai shows, then try again.",
                    ));
                }
                submitted.store(true, Ordering::SeqCst);
                let _ = code_tx.send(format!("{code}\n"));
                verifying.verifying();
                Ok(())
            }))
        };
        ctx.set_interaction(
            json!({"type": "browser", "id": ctx.flow_id, "url": url, "requiresConsent": false,
                // The localhost link needs no code. claude.ai's code page shows one to paste back.
                "acceptsCallback": !same_machine}),
            None,
            complete,
        );
        let exit = child.inner().wait().await;
        ctx.verifying();
        // The CLI may have changed the sign-in even when a check below fails.
        if change_pending.swap(false, Ordering::SeqCst) {
            self.on_changed().await;
        }
        if exit.ok().and_then(|status| status.code()) != Some(0) {
            return Err(failure(
                "Claude Code could not finish sign-in. Start sign-in again.",
            ));
        }
        if !self.is_signed_in().await {
            return Err(failure(
                "Claude Code did not report a signed-in account. Start sign-in again.",
            ));
        }
        drop(tasks);
        drop(directory);
        Ok(())
    }

    pub async fn logout(&self) -> Result<String, SetupError> {
        let failure = || SetupError::new("logout", "Could not sign out of Claude Code.");
        let result = self.run_auth_command(&["auth", "logout"]).await;
        let Ok(result) = result else {
            return Err(failure());
        };
        self.on_changed().await;
        if result.map(|(code, _)| code) != Some(0) {
            return Err(failure());
        }
        Ok("Signed out of Claude Code.".into())
    }
}
