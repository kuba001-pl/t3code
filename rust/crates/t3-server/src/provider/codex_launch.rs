//! How Codex is launched (`codexLaunchArgs.ts`, `withCodexAppServerClient`).

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::mpsc;

use super::acp::{AcpClient, AcpError, Inbound, Spawn};
use super::acp_flavor::instance_env;
use super::codex::CLIENT_NAME;
use super::codex_home::Layout;
use super::codex_managed::is_managed;
use super::pi_launch::tokenize_cli_args;
use crate::agent_scope::Agent;
use crate::orchestration::str_field;

const ARGS_VARIABLE: &str = "T3CODE_CODEX_LAUNCH_ARGS";
/// What could send a token of T3 to another provider (`makeCodexManagedRuntime`).
const NOT_MANAGED: [&str; 4] = [
    "ACCESS_TOKEN",
    ARGS_VARIABLE,
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
];
const UNLOAD_DELAY: [&str; 2] = ["-c", "thread_unload_delay_secs=0"];
const STRICT: &str = "--strict-config";

/// How a Codex instance is launched.
#[derive(Clone, PartialEq)]
pub struct Launch {
    pub binary: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<&'static str>,
}

/// The server's own variables an instance's Codex does not get.
pub(super) fn env_remove(instance: &Value) -> Vec<&'static str> {
    if is_managed(instance) {
        NOT_MANAGED.to_vec()
    } else {
        Vec::new()
    }
}

/// `resolveCodexLaunchArgs`: the variable wins over the instance's own arguments.
pub(super) fn configured_args(instance: &Value) -> Vec<String> {
    let own = instance_env(instance).into_iter().rev();
    let variable = own
        .into_iter()
        .find(|(name, _)| name == ARGS_VARIABLE)
        .map(|(_, args)| args)
        .or_else(|| std::env::var(ARGS_VARIABLE).ok())
        .filter(|args| !args.trim().is_empty() && !is_managed(instance));
    if let Some(variable) = variable {
        return tokenize_cli_args(&variable);
    }
    let configured = str_field(&instance["config"], "launchArgs").unwrap_or_default();
    let mut args = Layout::of(instance).launch_args();
    args.extend(tokenize_cli_args(configured));
    args
}

/// `makeCodexAppServerSpawnCommand`.
pub fn launch(instance: &Value) -> Launch {
    let config = &instance["config"];
    let binary = str_field(config, "binaryPath")
        .filter(|path| !path.trim().is_empty())
        .unwrap_or("codex")
        .to_owned();
    let mut args = vec!["app-server".to_owned()];
    args.extend(UNLOAD_DELAY.map(str::to_owned));
    args.extend(configured_args(instance));
    let mut env = instance_env(instance);
    // Codex records the originator at spawn; the shared model cache depends on it.
    const ORIGINATOR: &str = "CODEX_INTERNAL_ORIGINATOR_OVERRIDE";
    if !env.iter().any(|(name, _)| name == ORIGINATOR) && std::env::var_os(ORIGINATOR).is_none() {
        env.push((ORIGINATOR.to_owned(), CLIENT_NAME.to_owned()));
    }
    if let Some(home) = Layout::of(instance).effective {
        env.push(("CODEX_HOME".to_owned(), home.display().to_string()));
    }
    if !is_managed(instance) {
        super::vendor_path::append(&mut env);
    }
    let env_remove = env_remove(instance);
    env.retain(|(name, _)| !env_remove.contains(&name.as_str()));
    Launch {
        binary,
        args,
        env,
        env_remove,
    }
}

impl Launch {
    /// Starts the app-server.
    pub(super) async fn spawn(
        &self,
        cwd: &Path,
        log_label: &'static str,
        agent: Option<Agent<'_>>,
    ) -> Result<(Arc<AcpClient>, mpsc::UnboundedReceiver<Inbound>), AcpError> {
        let mut args = self.args.clone();
        // Strict config rejects the key before Codex 0.154.
        if args.iter().any(|arg| arg == STRICT)
            && !version_at_least(&self.binary, cwd, &self.env, (0, 154, 0)).await
        {
            args.drain(1..=UNLOAD_DELAY.len());
        }
        AcpClient::spawn_with(&Spawn {
            command: &self.binary,
            args: &args,
            cwd,
            env: self.env.clone(),
            env_remove: self.env_remove.clone(),
            clean_env: false,
            watch: None,
            jsonrpc_member: false,
            log_label,
            agent,
        })
        .await
    }
}

/// Whether the installed CLI is `minimum` or newer; an unknown version is not.
async fn version_at_least(
    binary: &str,
    cwd: &Path,
    env: &[(String, String)],
    minimum: (u64, u64, u64),
) -> bool {
    let version = super::status_codex::cli_version(binary, cwd, env).await;
    let Ok((true, Some(version))) = version else {
        return false;
    };
    let (core, prerelease) = match version.split_once('-') {
        Some((core, _)) => (core, true),
        None => (version.as_str(), false),
    };
    let mut parts = core.split('.').map(str::parse::<u64>);
    let (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch))) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let found = (major, minor, patch);
    found > minimum || (found == minimum && !prerelease)
}

/// Whether `daybreak` may be set for these arguments: strict config rejects it before 0.161.
pub(super) async fn takes_daybreak(
    args: &[String],
    binary: &str,
    cwd: &Path,
    env: &[(String, String)],
) -> bool {
    !args.iter().any(|arg| arg == STRICT) || version_at_least(binary, cwd, env, (0, 161, 0)).await
}

const PLUGIN_FEATURES: [&str; 3] = ["apps", "connectors", "plugins"];
const HOOK_FEATURES: [&str; 2] = ["hooks", "codex_hooks"];

/// `codexMcpListLaunchArgs`.
pub(super) fn mcp_list_args(args: &[String]) -> Vec<String> {
    let kept = kept_args(args, &[], &["--profile", "-p"]);
    without_enables(&kept, |feature| PLUGIN_FEATURES.contains(&feature))
}

/// `codexExecLaunchArgs`.
pub(super) fn exec_args(args: &[String]) -> Vec<String> {
    let flags = ["--local-provider", "--profile", "-p"];
    let kept = kept_args(args, &[STRICT, "--oss"], &flags);
    without_enables(&kept, |feature| {
        PLUGIN_FEATURES.contains(&feature) || HOOK_FEATURES.contains(&feature)
    })
}

/// `filterLaunchArgs`: the app-server arguments another Codex command also takes.
fn kept_args(args: &[String], switches: &[&str], value_flags: &[&str]) -> Vec<String> {
    let takes_value = |flag: &str| {
        ["--config", "-c", "--enable", "--disable"].contains(&flag) || value_flags.contains(&flag)
    };
    let mut kept = Vec::new();
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        // `-cname=value` is `-c=name=value`.
        let attached = ["-c", "-p"]
            .into_iter()
            .find_map(|flag| Some((flag, arg.strip_prefix(flag)?)))
            .filter(|(_, rest)| !rest.is_empty() && !rest.starts_with('='));
        let arg = match attached {
            Some((flag, rest)) => format!("{flag}={rest}"),
            None => arg.clone(),
        };
        if switches.contains(&arg.as_str()) {
            kept.push(arg);
        } else if takes_value(&arg) {
            if let Some(value) = args.next_if(|value| !value.starts_with('-')) {
                kept.extend([arg, value.clone()]);
            }
        } else if arg
            .split_once('=')
            .is_some_and(|(flag, _)| takes_value(flag))
        {
            kept.push(arg);
        }
    }
    kept
}

/// `omitFeatureEnables`: Codex can apply `--enable` after a later `-c` that turns a feature off.
fn without_enables(args: &[String], is_off: impl Fn(&str) -> bool) -> Vec<String> {
    let mut kept = Vec::new();
    for (index, arg) in args.iter().enumerate() {
        let enabled = match arg.strip_prefix("--enable") {
            Some("") => args.get(index + 1).map(String::as_str),
            Some(inline) => inline.strip_prefix('='),
            None if index > 0 && args[index - 1] == "--enable" => Some(arg.as_str()),
            None => None,
        };
        if !enabled.is_some_and(&is_off) {
            kept.push(arg.clone());
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_takes_only_the_arguments_it_knows() {
        let args = tokenize_cli_args(
            r#"--strict-config -cmodel="gpt 6" --enable apps --enable=web --listen ws://x -p work --enable hooks --config"#,
        );
        let kept = [
            "--strict-config",
            "-c=model=gpt 6",
            "--enable=web",
            "-p",
            "work",
        ];
        assert_eq!(exec_args(&args), kept);
        let kept = [
            "-c=model=gpt 6",
            "--enable=web",
            "-p",
            "work",
            "--enable",
            "hooks",
        ];
        assert_eq!(mcp_list_args(&args), kept);
    }
}
