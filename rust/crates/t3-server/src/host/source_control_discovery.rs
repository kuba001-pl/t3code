//! `server.discoverSourceControl`: which VCS tools and source control hosts this server can use
//! (`apps/server/src/sourceControl/SourceControlDiscovery.ts`, `SourceControlProviderRegistry.ts`,
//! `packages/source-control-core/src/server/discovery.ts` and each host's discovery spec).
//!
//! Gaps against Node:
//! - No login-shell PATH refresh before probing; executables resolve on this process's PATH.
//! - Feature flags are not read: TanStack Source (`tanstack_source`) is never listed and the GitHub
//!   app sign-in (`github_app_client_id`) is treated as off, so `appSignIn` is never set.
//! - The macOS wrong-CPU (`EBADARCH`) install hint is not produced.
//! - HTTP failure messages for the GitHub token check are approximated from the status code.
//!
//! `settings` must hold credentials as `getWithSecrets` does: literals resolved, secret references
//! as `{provider, reference}` (which read as unresolved, like Node when the provider is locked).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::settings_redaction::is_secret_reference;

const DEFAULT_PROBE_TIMEOUT_MS: u64 = 5_000;
const MAX_OUTPUT_BYTES: usize = 8_000;
const OUTPUT_TRUNCATED_MARKER: &str = "\n\n[truncated]";
const API_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

pub async fn discover(cwd: &Path, settings: &Map<String, Value>) -> Value {
    let vcs = futures_util::future::join_all(VCS_PROBES.iter().map(|probe| probe_vcs(probe, cwd)));
    let (vcs, providers) = tokio::join!(vcs, discover_providers(cwd, settings));
    json!({
        "versionControlSystems": vcs,
        "sourceControlProviders": providers.iter().map(Item::to_json).collect::<Vec<_>>(),
    })
}

async fn discover_providers(cwd: &Path, settings: &Map<String, Value>) -> Vec<Item> {
    let (github, origin, gitlab, gitcafe, forgejo, bitbucket, azure) = tokio::join!(
        github::probe(cwd, settings),
        origin::probe(cwd),
        async { probe_provider(&gitlab::spec(), cwd).await.0 },
        gitcafe::probe(cwd, settings),
        forgejo::probe(cwd),
        bitbucket::probe(settings),
        async { probe_provider(&azure::spec(), cwd).await.0 },
    );
    vec![github, origin, gitlab, gitcafe, forgejo, bitbucket, azure]
}

// ---------------------------------------------------------------------------------------------
// Wire shapes

fn option(value: Option<&str>) -> Value {
    match value {
        Some(value) => json!({"_tag": "Some", "value": value}),
        None => json!({"_tag": "None"}),
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Auth {
    status: &'static str,
    account: Option<String>,
    host: Option<String>,
    detail: Option<String>,
    accounts: Option<Vec<Value>>,
}

impl Auth {
    fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("status".into(), json!(self.status));
        object.insert("account".into(), option(self.account.as_deref()));
        object.insert("host".into(), option(self.host.as_deref()));
        object.insert("detail".into(), option(self.detail.as_deref()));
        if let Some(accounts) = &self.accounts {
            object.insert("accounts".into(), Value::Array(accounts.clone()));
        }
        Value::Object(object)
    }
}

fn non_blank(value: Option<&str>) -> Option<String> {
    value
        .map(js_trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// `providerAuth`.
fn provider_auth(
    status: &'static str,
    account: Option<&str>,
    host: Option<&str>,
    detail: Option<&str>,
) -> Auth {
    Auth {
        status,
        account: non_blank(account),
        host: non_blank(host),
        detail: non_blank(detail),
        accounts: None,
    }
}

fn unknown_auth(detail: Option<&str>) -> Auth {
    provider_auth("unknown", None, None, detail)
}

#[derive(Clone, Debug)]
struct Item {
    kind: &'static str,
    label: &'static str,
    executable: Option<&'static str>,
    available: bool,
    version: Option<String>,
    install_hint: String,
    detail: Option<String>,
    auth: Auth,
}

impl Item {
    fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("kind".into(), json!(self.kind));
        object.insert("label".into(), json!(self.label));
        if let Some(executable) = self.executable {
            object.insert("executable".into(), json!(executable));
        }
        object.insert("status".into(), json!(status_of(self.available)));
        object.insert("version".into(), option(self.version.as_deref()));
        object.insert("installHint".into(), json!(self.install_hint));
        object.insert("detail".into(), option(self.detail.as_deref()));
        object.insert("auth".into(), self.auth.to_json());
        Value::Object(object)
    }
}

fn status_of(available: bool) -> &'static str {
    if available { "available" } else { "missing" }
}

// ---------------------------------------------------------------------------------------------
// Text helpers (`discovery.ts`)

/// JS `String.prototype.trim`: Unicode whitespace plus the BOM.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn js_trim_start(text: &str) -> &str {
    text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// `text.split(/\r?\n/)`.
fn split_lines(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

static VT_CONTROL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"[\x{1B}\x{9B}][\[\]()#;?]*",
        r"(?:(?:(?:(?:;[-a-zA-Z0-9/#&.:=?%@~_]+)*",
        r"|[a-zA-Z0-9]+(?:;[-a-zA-Z0-9/#&.:=?%@~_]*)*)?",
        r"(?:\x{07}|\x{1B}\x{5C}|\x{9C}))",
        r"|(?:(?:[0-9]{1,4}(?:;[0-9]{0,4})*)?[0-9A-PR-TZcf-ntqry=><~]))",
    ))
    .expect("valid")
});

fn first_non_empty_line(text: &str) -> Option<String> {
    let stripped = VT_CONTROL.replace_all(text, "");
    split_lines(&stripped)
        .map(js_trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

#[derive(Clone, Debug, Default)]
struct AuthInput {
    stdout: String,
    stderr: String,
    exit_code: i32,
}

fn combined_auth_output(input: &AuthInput) -> String {
    [&input.stdout, &input.stderr]
        .into_iter()
        .filter(|entry| !js_trim(entry).is_empty())
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n")
}

static TOKEN_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[-\s]*token(?:\s+scopes?)?:").expect("valid"));

fn sanitized_auth_lines(text: &str) -> Vec<&str> {
    split_lines(text)
        .map(js_trim)
        .filter(|line| !line.is_empty() && !TOKEN_LINE.is_match(line))
        .collect()
}

fn first_safe_auth_line(text: &str) -> Option<String> {
    sanitized_auth_lines(text)
        .first()
        .map(|line| (*line).to_owned())
}

static CLI_HOST_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[^a-z0-9]+").expect("valid"));
static CLI_HOST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z0-9][a-z0-9.-]*(?::\d+)?$").expect("valid"));

fn parse_cli_host(text: &str) -> Option<String> {
    sanitized_auth_lines(text)
        .into_iter()
        .map(|line| CLI_HOST_PREFIX.replace(line, "").into_owned())
        .find(|line| CLI_HOST.is_match(line))
}

fn match_first(text: &str, patterns: &[&Regex]) -> Option<String> {
    patterns.iter().find_map(|pattern| {
        let value = js_trim(pattern.captures(text)?.get(1)?.as_str());
        (!value.is_empty()).then(|| value.to_owned())
    })
}

// ---------------------------------------------------------------------------------------------
// Processes (`VcsProcess.run`)

#[derive(Debug)]
enum ProcessError {
    Spawn { message: String, missing: bool },
    Exit { message: String, code: i32 },
    Timeout { message: String, timeout_ms: u64 },
    Other { message: String },
}

impl ProcessError {
    fn message(&self) -> &str {
        match self {
            Self::Spawn { message, .. }
            | Self::Exit { message, .. }
            | Self::Timeout { message, .. }
            | Self::Other { message } => message,
        }
    }

    fn is_missing_executable(&self) -> bool {
        matches!(self, Self::Spawn { missing: true, .. })
    }
}

struct Run<'a> {
    operation: &'a str,
    command: &'a str,
    args: &'a [String],
    cwd: &'a Path,
    env: &'a [(String, String)],
    allow_non_zero_exit: bool,
    timeout_ms: u64,
    append_truncation_marker: bool,
}

fn decode_output(bytes: &[u8], marker: bool) -> String {
    if bytes.len() <= MAX_OUTPUT_BYTES {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut text = String::from_utf8_lossy(&bytes[..MAX_OUTPUT_BYTES]).into_owned();
    if marker {
        text.push_str(OUTPUT_TRUNCATED_MARKER);
    }
    text
}

/// `classifyNonZeroExit` without a command classifier, as discovery runs.
fn exit_detail(stderr: &str) -> &'static str {
    let normalized = stderr.to_lowercase();
    if [
        "authentication failed",
        "not logged in",
        "no oauth token",
        "unauthorized",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
    {
        "Authentication failed."
    } else if [
        "api rate limit",
        "rate limit exceeded",
        "secondary rate limit",
        "too many requests",
        "http 429",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
    {
        "API rate limit exceeded."
    } else {
        "Process exited with a non-zero status."
    }
}

async fn run(input: Run<'_>) -> Result<AuthInput, ProcessError> {
    let context = format!(
        "{}: {} ({})",
        input.operation,
        input.command,
        input.cwd.display()
    );
    let mut command = tokio::process::Command::new(input.command);
    command
        .args(input.args)
        .current_dir(input.cwd)
        .envs(input.env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn().map_err(|error| ProcessError::Spawn {
        message: format!("VCS process failed to spawn in {context}"),
        missing: error.kind() == std::io::ErrorKind::NotFound,
    })?;
    let output = tokio::time::timeout(
        Duration::from_millis(input.timeout_ms),
        child.wait_with_output(),
    )
    .await
    .map_err(|_| ProcessError::Timeout {
        message: format!(
            "VCS process timed out in {context} after {}ms",
            input.timeout_ms
        ),
        timeout_ms: input.timeout_ms,
    })?
    .map_err(|_| ProcessError::Other {
        message: format!("VCS process failed to read output in {context}"),
    })?;
    let Some(code) = output.status.code() else {
        return Err(ProcessError::Other {
            message: format!("VCS process completed without an exit code in {context}"),
        });
    };
    let stdout = decode_output(&output.stdout, input.append_truncation_marker);
    let stderr = decode_output(&output.stderr, input.append_truncation_marker);
    if !input.allow_non_zero_exit && code != 0 {
        return Err(ProcessError::Exit {
            message: format!(
                "VCS process failed in {context} exited with {code} - {}",
                exit_detail(&stderr)
            ),
            code,
        });
    }
    Ok(AuthInput {
        stdout,
        stderr,
        exit_code: code,
    })
}

/// `resolveSpawnExecutableWithNode` on POSIX: a file with an execute bit on `PATH`.
fn is_executable_on_path(executable: &str) -> bool {
    fn is_executable(path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    if executable.contains('/') {
        return is_executable(Path::new(executable));
    }
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':').any(|entry| {
        let entry = if entry.is_empty() { "." } else { entry };
        !path.is_empty() && is_executable(&Path::new(entry).join(executable))
    })
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).to_owned()).collect()
}

// ---------------------------------------------------------------------------------------------
// Probes

/// `probeFailureHint` behind `failedProbeHint`.
fn failed_probe_hint(
    executable: &str,
    version_args: &[String],
    rejected_version_means_missing: bool,
    install_hint: &str,
    error: &ProcessError,
) -> String {
    if error.is_missing_executable()
        || (rejected_version_means_missing && matches!(error, ProcessError::Exit { .. }))
    {
        return install_hint.to_owned();
    }
    let command = std::iter::once(executable)
        .chain(version_args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    let outcome = match error {
        ProcessError::Timeout { timeout_ms, .. } => format!("timed out after {timeout_ms}ms"),
        ProcessError::Exit { code, .. } => format!("exited with status {code}"),
        _ => "failed".to_owned(),
    };
    format!("`{command}` {outcome}. Check the `{executable}` that the server's PATH resolves.")
}

struct VcsProbe {
    kind: &'static str,
    label: &'static str,
    executable: &'static str,
    implemented: bool,
    install_hint: &'static str,
}

const VCS_PROBES: [VcsProbe; 2] = [
    VcsProbe {
        kind: "git",
        label: "Git",
        executable: "git",
        implemented: true,
        install_hint: "Install Git from https://git-scm.com/downloads or with your package manager.",
    },
    VcsProbe {
        kind: "jj",
        label: "Jujutsu",
        executable: "jj",
        implemented: false,
        install_hint: "Install Jujutsu with `brew install jj` or from https://github.com/jj-vcs/jj.",
    },
];

async fn probe_vcs(probe: &VcsProbe, cwd: &Path) -> Value {
    let version_args = strings(&["--version"]);
    let (available, version, install_hint, detail) = if !is_executable_on_path(probe.executable) {
        (false, None, probe.install_hint.to_owned(), None)
    } else {
        match run(Run {
            operation: "source-control.discovery.probe",
            command: probe.executable,
            args: &version_args,
            cwd,
            env: &[],
            allow_non_zero_exit: false,
            timeout_ms: DEFAULT_PROBE_TIMEOUT_MS,
            append_truncation_marker: true,
        })
        .await
        {
            Ok(output) => (
                true,
                first_non_empty_line(&output.stdout)
                    .or_else(|| first_non_empty_line(&output.stderr)),
                probe.install_hint.to_owned(),
                None,
            ),
            Err(error) => (
                false,
                None,
                failed_probe_hint(
                    probe.executable,
                    &version_args,
                    false,
                    probe.install_hint,
                    &error,
                ),
                non_blank(Some(error.message())),
            ),
        }
    };
    json!({
        "kind": probe.kind,
        "implemented": probe.implemented,
        "label": probe.label,
        "executable": probe.executable,
        "status": status_of(available),
        "version": option(version.as_deref()),
        "installHint": install_hint,
        "detail": option(detail.as_deref()),
    })
}

type ParseAuth = Box<dyn Fn(&AuthInput) -> Auth + Send + Sync>;
type ProbeEnv = fn(&[String]) -> Vec<(String, String)>;

/// `SourceControlCliDiscoverySpec`.
struct CliSpec {
    kind: &'static str,
    label: &'static str,
    executable: &'static str,
    version_args: Vec<String>,
    rejected_version_means_missing: bool,
    auth_args: Vec<String>,
    auth_retry_args: Vec<Vec<String>>,
    /// Environment overrides for one auth probe (`probeEnv`).
    probe_env: Option<ProbeEnv>,
    /// Environment every spawn of this probe gets (a wrapping `process.run`).
    process_env: Vec<(String, String)>,
    timeout_ms: u64,
    install_hint: String,
    parse_auth: ParseAuth,
}

/// `probeSourceControlProvider` for a CLI spec. Also returns the last auth output parsed.
async fn probe_provider(spec: &CliSpec, cwd: &Path) -> (Item, Option<AuthInput>) {
    let missing = |mut item: Item| {
        item.auth = unknown_auth(Some(&item.install_hint));
        item
    };
    if !is_executable_on_path(spec.executable) {
        let item = Item {
            kind: spec.kind,
            label: spec.label,
            executable: Some(spec.executable),
            available: false,
            version: None,
            install_hint: spec.install_hint.clone(),
            detail: None,
            auth: unknown_auth(None),
        };
        return (missing(item), None);
    }
    if spec.rejected_version_means_missing {
        let item = probe_version(spec, cwd).await;
        if !item.available {
            return (missing(item), None);
        }
        let (auth, input) = probe_auth(spec, cwd).await;
        return (Item { auth, ..item }, input);
    }
    let (item, (auth, input)) = tokio::join!(probe_version(spec, cwd), probe_auth(spec, cwd));
    if item.available {
        (Item { auth, ..item }, input)
    } else {
        (missing(item), input)
    }
}

async fn probe_version(spec: &CliSpec, cwd: &Path) -> Item {
    let result = run(Run {
        operation: "source-control.discovery.probe",
        command: spec.executable,
        args: &spec.version_args,
        cwd,
        env: &spec.process_env,
        allow_non_zero_exit: false,
        timeout_ms: spec.timeout_ms,
        append_truncation_marker: true,
    })
    .await;
    let base = Item {
        kind: spec.kind,
        label: spec.label,
        executable: Some(spec.executable),
        available: false,
        version: None,
        install_hint: spec.install_hint.clone(),
        detail: None,
        auth: unknown_auth(None),
    };
    match result {
        Ok(output) => Item {
            available: true,
            version: first_non_empty_line(&output.stdout)
                .or_else(|| first_non_empty_line(&output.stderr)),
            ..base
        },
        Err(error) => Item {
            install_hint: failed_probe_hint(
                spec.executable,
                &spec.version_args,
                spec.rejected_version_means_missing,
                &spec.install_hint,
                &error,
            ),
            detail: non_blank(Some(error.message())),
            ..base
        },
    }
}

async fn probe_auth(spec: &CliSpec, cwd: &Path) -> (Auth, Option<AuthInput>) {
    let run_auth = |args: Vec<String>| async move {
        let mut env = spec
            .probe_env
            .map(|probe_env| probe_env(&args))
            .unwrap_or_default();
        env.extend(spec.process_env.iter().cloned());
        match run(Run {
            operation: "source-control.discovery.auth",
            command: spec.executable,
            args: &args,
            cwd,
            env: &env,
            allow_non_zero_exit: true,
            timeout_ms: spec.timeout_ms,
            append_truncation_marker: true,
        })
        .await
        {
            Ok(input) => ((spec.parse_auth)(&input), Some(input)),
            Err(error) => (unknown_auth(Some(error.message())), None),
        }
    };
    let first = run_auth(spec.auth_args.clone()).await;
    if first.0.status != "unauthenticated" {
        return first;
    }
    let mut last_input = first.1.clone();
    for args in &spec.auth_retry_args {
        let retry = run_auth(args.clone()).await;
        if retry.1.is_some() {
            last_input = retry.1.clone();
        }
        if retry.0.status == "authenticated" {
            return retry;
        }
    }
    (first.0, last_input)
}

// ---------------------------------------------------------------------------------------------
// Settings credentials

fn host_settings<'a>(
    settings: &'a Map<String, Value>,
    kind: &str,
) -> Option<&'a Map<String, Value>> {
    settings.get("sourceControlHosts")?.get(kind)?.as_object()
}

/// `requireSettingsSecretLiteral`: the literal, or the unresolved-provider message.
fn require_secret_literal(
    value: Option<&Value>,
    settings: &Map<String, Value>,
) -> Result<String, String> {
    match value {
        Some(reference) if is_secret_reference(reference) => {
            let provider = reference
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let label = settings
                .get("secretProviders")
                .and_then(|providers| providers.get(provider))
                .and_then(|entry| entry.get("label"))
                .and_then(Value::as_str)
                .map(js_trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(provider);
            Err(format!(
                "Could not read the credential from the secret provider \"{label}\". Unlock or fix it in Settings, then try again."
            ))
        }
        Some(Value::String(literal)) => Ok(js_trim(literal).to_owned()),
        _ => Ok(String::new()),
    }
}

fn http_client(timeout: Duration) -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("t3code")
        .build()
        .ok()
}

// ---------------------------------------------------------------------------------------------
// GitHub

mod github {
    use super::*;

    pub(super) const INSTALL_HINT: &str = "Install the GitHub command-line tool (`gh`) via https://cli.github.com/ or your package manager (for example `brew install gh`).";

    #[derive(Clone, Debug, Default)]
    pub(super) struct HostChoice {
        pub account: Option<String>,
        pub enabled: bool,
    }

    /// The `hosts` and `tokens` of GitHub's host settings.
    #[derive(Clone, Debug, Default)]
    pub(super) struct Settings {
        pub hosts: HashMap<String, HostChoice>,
        pub tokens: Map<String, Value>,
    }

    pub(super) fn read_settings(saved: Option<&Map<String, Value>>) -> Settings {
        let Some(saved) = saved else {
            return Settings::default();
        };
        let hosts = saved
            .get("hosts")
            .and_then(Value::as_object)
            .map(|hosts| {
                hosts
                    .iter()
                    .filter_map(|(host, choice)| {
                        let choice = choice.as_object()?;
                        Some((
                            js_trim(host).to_lowercase(),
                            HostChoice {
                                account: non_blank(choice.get("account").and_then(Value::as_str)),
                                enabled: choice
                                    .get("enabled")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true),
                            },
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let tokens = saved
            .get("tokens")
            .and_then(Value::as_object)
            .map(|tokens| {
                tokens
                    .iter()
                    .map(|(host, value)| (js_trim(host).to_lowercase(), value.clone()))
                    .collect()
            })
            .unwrap_or_default();
        Settings { hosts, tokens }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct Account {
        pub host: String,
        pub account: String,
        pub authenticated: bool,
        pub active: bool,
        pub error: Option<String>,
        pub environment_variable: Option<String>,
    }

    static ENVIRONMENT_TOKEN_SOURCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:GH|GITHUB)_(?:ENTERPRISE_)?TOKEN$").expect("valid"));

    /// `parseGitHubAuthStatus`: `None` when stdout is not `gh auth status --json hosts`.
    pub(super) fn parse_auth_status(text: &str) -> Option<Vec<Account>> {
        let value: Value = serde_json::from_str(text).ok()?;
        let hosts = value.as_object()?.get("hosts")?.as_object()?;
        let mut accounts = Vec::new();
        for entries in hosts.values() {
            for entry in entries.as_array()? {
                let entry = entry.as_object()?;
                let state = entry.get("state")?.as_str()?;
                let active = entry.get("active")?.as_bool()?;
                let host = entry.get("host")?.as_str()?;
                let login = entry.get("login")?.as_str()?;
                let error = match entry.get("error") {
                    None => None,
                    Some(value) => Some(value.as_str()?),
                };
                let token_source = match entry.get("tokenSource") {
                    None => None,
                    Some(value) => Some(value.as_str()?),
                };
                let (host, login) = (js_trim(host), js_trim(login));
                if host.is_empty() || login.is_empty() {
                    continue;
                }
                accounts.push(Account {
                    host: host.to_lowercase(),
                    account: login.to_owned(),
                    authenticated: state == "success",
                    active,
                    error: non_blank(error),
                    environment_variable: token_source
                        .filter(|source| ENVIRONMENT_TOKEN_SOURCE.is_match(source))
                        .map(str::to_owned),
                });
            }
        }
        Some(accounts)
    }

    fn find_authenticated<'a>(accounts: &[&'a Account]) -> Option<&'a Account> {
        accounts
            .iter()
            .find(|a| a.authenticated && a.active)
            .or_else(|| accounts.iter().find(|a| a.authenticated))
            .copied()
    }

    fn effective_account<'a>(
        host: &str,
        accounts: &'a [Account],
        settings: &Settings,
    ) -> Option<&'a Account> {
        let choice = settings.hosts.get(host);
        if choice.is_some_and(|choice| !choice.enabled) {
            return None;
        }
        let usable: Vec<&Account> = accounts
            .iter()
            .filter(|a| a.host == host && a.authenticated)
            .collect();
        usable
            .iter()
            .find(|a| a.environment_variable.is_some())
            .copied()
            .or_else(|| {
                let wanted = choice?.account.as_deref()?;
                usable.iter().find(|a| a.account == wanted).copied()
            })
            .or_else(|| find_authenticated(&usable))
    }

    fn accounts_json(accounts: &[Account]) -> Vec<Value> {
        accounts
            .iter()
            .map(|entry| {
                let mut object = Map::new();
                object.insert("host".into(), json!(entry.host));
                object.insert("account".into(), json!(entry.account));
                object.insert("active".into(), json!(entry.active));
                object.insert("authenticated".into(), json!(entry.authenticated));
                if let Some(error) = &entry.error {
                    object.insert("error".into(), json!(error));
                }
                if let Some(variable) = &entry.environment_variable {
                    object.insert("environmentVariable".into(), json!(variable));
                }
                Value::Object(object)
            })
            .collect()
    }

    /// `parseGitHubAuth`.
    pub(super) fn parse_auth(input: &AuthInput, settings: &Settings) -> Auth {
        let output = combined_auth_output(input);
        let status = parse_auth_status(&input.stdout);
        let parsed = status.is_some();
        let accounts = status.unwrap_or_default();
        let mut hosts: Vec<&str> = Vec::new();
        for account in &accounts {
            if !hosts.contains(&account.host.as_str()) {
                hosts.push(&account.host);
            }
        }
        let all: Vec<&Account> = accounts.iter().collect();
        let fallback = find_authenticated(&all);
        let ordered: Vec<&str> = match fallback {
            Some(fallback) => std::iter::once(fallback.host.as_str())
                .chain(hosts.iter().copied().filter(|h| *h != fallback.host))
                .collect(),
            None => hosts,
        };
        let chosen = ordered
            .iter()
            .find_map(|host| effective_account(host, &accounts, settings));
        let listed = parsed.then(|| accounts_json(&accounts));
        let with_accounts = |auth: Auth| Auth {
            accounts: listed.clone(),
            ..auth
        };

        if let Some(chosen) = chosen {
            let detail = chosen.environment_variable.as_ref().map(|variable| {
                format!(
                    "Using {variable} from the server environment; it overrides the account chosen in Settings."
                )
            });
            return with_accounts(provider_auth(
                "authenticated",
                Some(&chosen.account),
                Some(&chosen.host),
                detail.as_deref(),
            ));
        }
        if let Some(fallback) = fallback {
            return with_accounts(provider_auth(
                "unauthenticated",
                None,
                Some(&fallback.host),
                Some(
                    "Every GitHub host gh is signed in to is turned off in Settings → Source control & issues.",
                ),
            ));
        }
        if parsed {
            let failed = accounts.iter().find(|a| a.active).or(accounts.first());
            return with_accounts(provider_auth(
                "unauthenticated",
                None,
                failed.map(|a| a.host.as_str()),
                Some(failed.and_then(|a| a.error.as_deref()).unwrap_or(
                    "Run `gh auth login` to authenticate GitHub CLI with an active account.",
                )),
            ));
        }
        if input.exit_code != 0 && output.contains("unknown flag: --json") {
            return provider_auth(
                "unknown",
                None,
                None,
                Some(
                    "GitHub CLI is too old to report sign-in status. Update `gh` to 2.81.0 or newer (for example `brew upgrade gh`) and rescan.",
                ),
            );
        }
        if input.exit_code != 0 {
            return provider_auth(
                "unauthenticated",
                None,
                None,
                Some(
                    &first_safe_auth_line(&output).unwrap_or_else(|| {
                        "Run `gh auth login` to authenticate GitHub CLI.".into()
                    }),
                ),
            );
        }
        provider_auth(
            "unknown",
            None,
            None,
            Some(
                &first_safe_auth_line(&output)
                    .unwrap_or_else(|| "GitHub CLI auth status could not be parsed.".into()),
            ),
        )
    }

    const SESSION_ADDRESS_PREFIX: &str = "DBUS_SESSION_BUS_ADDRESS=";

    /// `makeGhProcess`: without a discoverable session bus gh's keyring lookup would autolaunch a
    /// `dbus-launch` daemon that outlives it, so the bus is turned off.
    fn gh_process_env() -> Vec<(String, String)> {
        let address = env_value("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
        if !address.is_empty() && address != "autolaunch:" {
            return Vec::new();
        }
        let runtime_dir = format!("/run/user/{}", rustix::process::getuid().as_raw());
        let bus = Path::new(&runtime_dir).join("bus");
        let bus_present = match std::fs::symlink_metadata(&bus) {
            Ok(_) => true,
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        };
        if cfg!(target_os = "macos") || bus_present {
            return Vec::new();
        }
        let session = std::fs::read_to_string(Path::new(&runtime_dir).join("dbus-session"))
            .unwrap_or_default();
        let no_bus = match session.strip_prefix(SESSION_ADDRESS_PREFIX) {
            None => true,
            Some(rest) => rest.trim_end_matches(['\n', '\r']).is_empty(),
        };
        if no_bus {
            vec![("DBUS_SESSION_BUS_ADDRESS".into(), "disabled:".into())]
        } else {
            Vec::new()
        }
    }

    fn environment_token_variable() -> Option<&'static str> {
        ["GH_TOKEN", "GITHUB_TOKEN"]
            .into_iter()
            .find(|name| env_value(name).is_some_and(|v| !js_trim(&v).is_empty()))
    }

    enum Viewer {
        Login(String),
        /// Answered, but not with a readable account.
        Unreadable,
        Refused,
        Failed(String),
    }

    async fn viewer(token: &str) -> Viewer {
        let Some(client) = http_client(Duration::from_secs(30)) else {
            return Viewer::Failed("Could not reach GitHub at github.com.".into());
        };
        let response = client
            .get("https://api.github.com/user")
            .bearer_auth(token)
            .header("accept", "application/vnd.github+json")
            .send()
            .await;
        let Ok(response) = response else {
            return Viewer::Failed("Could not reach GitHub at github.com.".into());
        };
        let status = response.status().as_u16();
        let remaining_zero = response
            .headers()
            .get("x-ratelimit-remaining")
            .is_some_and(|v| v.as_bytes() == b"0");
        let body = response.text().await.unwrap_or_default();
        let parsed: Option<Value> = serde_json::from_str(&body).ok();
        match status {
            200..=299 => parsed
                .as_ref()
                .and_then(|v| v.get("login"))
                .and_then(Value::as_str)
                .map_or(Viewer::Unreadable, |login| Viewer::Login(login.to_owned())),
            401 => Viewer::Refused,
            429 => Viewer::Failed("GitHub API rate limit exceeded.".into()),
            403 if remaining_zero => Viewer::Failed("GitHub API rate limit exceeded.".into()),
            _ => {
                let message = parsed
                    .as_ref()
                    .and_then(|v| v.get("message"))
                    .and_then(Value::as_str)
                    .filter(|m| !m.is_empty());
                Viewer::Failed(match message {
                    Some(message) => format!("GitHub returned an error: {message}"),
                    None => format!("GitHub returned HTTP {status}."),
                })
            }
        }
    }

    pub(super) async fn probe(cwd: &Path, all: &Map<String, Value>) -> Item {
        let settings = read_settings(host_settings(all, "github"));
        let parse_settings = settings.clone();
        let spec = CliSpec {
            kind: "github",
            label: "GitHub",
            executable: "gh",
            version_args: strings(&["--version"]),
            rejected_version_means_missing: false,
            auth_args: strings(&["auth", "status", "--json", "hosts"]),
            auth_retry_args: Vec::new(),
            probe_env: None,
            process_env: gh_process_env(),
            timeout_ms: DEFAULT_PROBE_TIMEOUT_MS,
            install_hint: INSTALL_HINT.into(),
            parse_auth: Box::new(move |input| parse_auth(input, &parse_settings)),
        };
        let (cli, _) = probe_provider(&spec, cwd).await;
        let dot_com_enabled = settings.hosts.get("github.com").is_none_or(|c| c.enabled);
        let saved = require_secret_literal(settings.tokens.get("github.com"), all);
        let saved = match saved {
            Err(message) if dot_com_enabled => {
                return Item {
                    available: true,
                    auth: provider_auth(
                        "unauthenticated",
                        None,
                        Some("github.com"),
                        Some(&message),
                    ),
                    ..cli
                };
            }
            Err(_) => String::new(),
            Ok(token) => token,
        };
        let saved_token = !saved.is_empty();
        let variable = environment_token_variable();
        let token_source = if saved_token {
            Some("the token saved in Settings")
        } else {
            variable
        };
        let Some(token_source) = token_source.filter(|_| dot_com_enabled) else {
            return cli;
        };
        let token = if saved_token {
            saved
        } else {
            variable
                .and_then(env_value)
                .map(|v| js_trim(&v).to_owned())
                .unwrap_or_default()
        };
        let variable = variable.unwrap_or_default();
        let auth = match viewer(&token).await {
            Viewer::Login(login) => provider_auth(
                "authenticated",
                Some(&login),
                Some("github.com"),
                Some(&if saved_token {
                    "Using the token saved in Settings; it overrides GH_TOKEN and the gh login."
                        .to_owned()
                } else {
                    format!(
                        "Using {variable} from the server environment; it overrides the account chosen in Settings."
                    )
                }),
            ),
            Viewer::Failed(message) => provider_auth(
                "unknown",
                None,
                Some("github.com"),
                Some(&if saved_token {
                    format!("Could not check {token_source}: {message}")
                } else {
                    format!("Could not check the token in {token_source}: {message}")
                }),
            ),
            Viewer::Refused | Viewer::Unreadable => provider_auth(
                "unauthenticated",
                None,
                Some("github.com"),
                Some(&if saved_token {
                    "GitHub refused the token saved in Settings. Replace or remove it in Settings → Source control & issues.".to_owned()
                } else {
                    format!(
                        "GitHub refused the token in {token_source}. Replace it, or unset it to use `gh auth login`."
                    )
                }),
            ),
        };
        Item {
            available: true,
            auth: Auth {
                accounts: cli.auth.accounts.clone(),
                ..auth
            },
            ..cli
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Cursor Origin

mod origin {
    use super::*;

    const INSTALL_HINT: &str = "Install the Origin CLI with `curl -fsSL https://downloads.cursor.com/origin/install.sh | sh`, then run `origin auth login`.";

    #[derive(Debug, PartialEq)]
    pub(super) struct Status {
        pub authenticated: bool,
        pub token_valid: Option<bool>,
        pub email: Option<String>,
    }

    /// `parseOriginAuthStatus`.
    pub(super) fn parse_status(raw: &str) -> Option<Status> {
        let value: Value = serde_json::from_str(raw).ok()?;
        let object = value.as_object()?;
        let authenticated = object.get("authenticated")?.as_bool()?;
        let token_valid = match object.get("tokenValid") {
            None => None,
            Some(value) => Some(value.as_bool()?),
        };
        let email = match object.get("account") {
            None | Some(Value::Null) => None,
            Some(Value::Object(account)) => match account.get("email") {
                None | Some(Value::Null) => None,
                Some(Value::String(email)) => Some(email.clone()),
                Some(_) => return None,
            },
            Some(_) => return None,
        };
        Some(Status {
            authenticated,
            token_valid,
            email,
        })
    }

    pub(super) fn parse_auth(input: &AuthInput) -> Auth {
        let Some(status) = parse_status(&input.stdout) else {
            return provider_auth("unknown", None, None, None);
        };
        if status.authenticated && status.token_valid != Some(false) {
            provider_auth(
                "authenticated",
                status.email.as_deref(),
                Some("origin.cursor.com"),
                None,
            )
        } else {
            provider_auth(
                "unauthenticated",
                None,
                None,
                Some("Run `origin auth login` to sign in to Cursor Origin."),
            )
        }
    }

    /// `OriginCli.personalNamespace`: the slug of the account's user namespace.
    async fn personal_namespace(cwd: &Path) -> Option<String> {
        let output = run(Run {
            operation: "CursorOrigin.authToken",
            command: "origin",
            args: &strings(&["auth", "token"]),
            cwd,
            env: &[("NO_COLOR".into(), "1".into())],
            allow_non_zero_exit: true,
            timeout_ms: 30_000,
            append_truncation_marker: false,
        })
        .await
        .ok()?;
        let token = js_trim(&output.stdout);
        if output.exit_code != 0 || token.is_empty() {
            return None;
        }
        let response = http_client(Duration::from_secs(30))?
            .get("https://api.cursor.com/v1/origin/namespaces")
            .bearer_auth(token)
            .header("accept", "application/json")
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let body = response.text().await.ok()?;
        let body = if js_trim(&body).is_empty() {
            "{}"
        } else {
            &body
        };
        let list: Value = serde_json::from_str(body).ok()?;
        list.get("namespaces")?
            .as_array()?
            .iter()
            .find(|entry| entry["namespace"]["type"] == "user")?["namespace"]["slug"]
            .as_str()
            .filter(|slug| !slug.is_empty())
            .map(str::to_owned)
    }

    pub(super) async fn probe(cwd: &Path) -> Item {
        let spec = CliSpec {
            kind: "cursor-origin",
            label: "Cursor Origin",
            executable: "origin",
            version_args: strings(&["--version"]),
            rejected_version_means_missing: false,
            auth_args: strings(&["auth", "status", "--json"]),
            auth_retry_args: Vec::new(),
            probe_env: None,
            process_env: Vec::new(),
            timeout_ms: DEFAULT_PROBE_TIMEOUT_MS,
            install_hint: INSTALL_HINT.into(),
            parse_auth: Box::new(parse_auth),
        };
        let (item, _) = probe_provider(&spec, cwd).await;
        if !item.available || item.auth.status != "authenticated" {
            return item;
        }
        let namespace = personal_namespace(cwd).await;
        Item {
            auth: Auth {
                account: namespace,
                ..item.auth.clone()
            },
            ..item
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GitLab

mod gitlab {
    use super::*;

    const ENVIRONMENT_TOKEN_VARIABLES: [&str; 3] =
        ["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN"];

    static HOST_LINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?|\[[a-f0-9:.]+\])(?::\d+)?$")
            .expect("valid")
    });
    static LOGGED_IN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)Logged in to .+? as\s+([^\s(]+)").expect("valid"));
    static AS_ACCOUNT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)Logged in to .* as\s+([^\s(]+)").expect("valid"));
    static ACCOUNT_WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)Logged in to .* account\s+([^\s(]+)").expect("valid"));
    static ACCOUNT_FIELD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)account:\s*([^\s(]+)").expect("valid"));
    static SCHEME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9+.-]*://").expect("valid"));

    /// `parseGitLabAuthStatusHosts`: each host line and the account its block names.
    pub(super) fn parse_hosts(text: &str) -> Vec<(String, Option<String>)> {
        let mut hosts = Vec::new();
        let mut current: Option<String> = None;
        let mut lines: Vec<&str> = Vec::new();
        let flush = |current: &mut Option<String>,
                     lines: &mut Vec<&str>,
                     hosts: &mut Vec<(String, Option<String>)>| {
            if let Some(host) = current.take() {
                let joined = lines.join("\n");
                let account = LOGGED_IN
                    .captures(&joined)
                    .and_then(|c| c.get(1))
                    .map(|m| js_trim(m.as_str()).to_owned())
                    .filter(|a| !a.is_empty());
                hosts.push((host, account));
            }
            lines.clear();
        };
        for raw in split_lines(text) {
            let line = js_trim(raw);
            if line.is_empty() {
                continue;
            }
            if raw.len() == js_trim_start(raw).len() && HOST_LINE.is_match(line) {
                flush(&mut current, &mut lines, &mut hosts);
                current = Some(line.to_lowercase());
                continue;
            }
            if current.is_some() {
                lines.push(line);
            }
        }
        flush(&mut current, &mut lines, &mut hosts);
        hosts
    }

    /// `parseGitLabAuth`.
    pub(super) fn parse_auth(input: &AuthInput) -> Auth {
        let output = combined_auth_output(input);
        let authenticated = parse_hosts(&output)
            .into_iter()
            .find(|(_, account)| account.is_some());
        let account = authenticated
            .as_ref()
            .and_then(|(_, account)| account.clone())
            .or_else(|| match_first(&output, &[&AS_ACCOUNT, &ACCOUNT_WORD, &ACCOUNT_FIELD]));
        let host = authenticated
            .map(|(host, _)| host)
            .or_else(|| parse_cli_host(&output));
        if let Some(account) = account {
            return provider_auth("authenticated", Some(&account), host.as_deref(), None);
        }
        let (status, fallback) = if input.exit_code != 0 {
            (
                "unauthenticated",
                "Run `glab auth login` to authenticate GitLab CLI.",
            )
        } else {
            ("unknown", "GitLab CLI auth status could not be parsed.")
        };
        provider_auth(
            status,
            None,
            host.as_deref(),
            Some(&first_safe_auth_line(&output).unwrap_or_else(|| fallback.into())),
        )
    }

    fn host_of(value: &str) -> String {
        let lower = js_trim(value).to_lowercase();
        let without_scheme = SCHEME.replace(&lower, "");
        match without_scheme.find('/') {
            Some(index) => without_scheme[..index].to_owned(),
            None => without_scheme.into_owned(),
        }
    }

    fn default_host() -> String {
        host_of(
            &env_value("GITLAB_HOST")
                .map(|v| js_trim(&v).to_owned())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "gitlab.com".into()),
        )
    }

    fn has_environment_token() -> bool {
        ENVIRONMENT_TOKEN_VARIABLES
            .iter()
            .any(|name| env_value(name).is_some_and(|v| !js_trim(&v).is_empty()))
    }

    /// A probe that names no host covers every glab login, so it runs without the env token.
    fn probe_env(args: &[String]) -> Vec<(String, String)> {
        let named = args.iter().position(|arg| arg == "--hostname");
        if let Some(index) = named
            && host_of(args.get(index + 1).map_or("", String::as_str)) == default_host()
        {
            return Vec::new();
        }
        ENVIRONMENT_TOKEN_VARIABLES
            .iter()
            .map(|name| ((*name).to_owned(), String::new()))
            .collect()
    }

    pub(super) fn spec() -> CliSpec {
        let mut retry = vec![strings(&["auth", "status", "--all"])];
        if has_environment_token() {
            retry.push(vec![
                "auth".into(),
                "status".into(),
                "--hostname".into(),
                default_host(),
            ]);
        }
        CliSpec {
            kind: "gitlab",
            label: "GitLab",
            executable: "glab",
            version_args: strings(&["--version"]),
            rejected_version_means_missing: false,
            auth_args: strings(&["auth", "status"]),
            auth_retry_args: retry,
            probe_env: Some(probe_env),
            process_env: Vec::new(),
            timeout_ms: DEFAULT_PROBE_TIMEOUT_MS,
            install_hint: "Install the GitLab command-line tool (`glab`) from https://gitlab.com/gitlab-org/cli or your package manager (for example `brew install glab`).".into(),
            parse_auth: Box::new(parse_auth),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GitCafe

mod gitcafe {
    use super::*;

    const AUTH_HOST: &str = "git.cafe";

    fn decode_auth(stdout: &str) -> Option<String> {
        let value: Value = serde_json::from_str(js_trim(stdout)).ok()?;
        if value.get("schemaVersion")? != &json!(1) {
            return None;
        }
        let data = value.get("data")?.as_object()?;
        data.get("host")?.as_str()?;
        non_blank(Some(data.get("username")?.as_str()?))
    }

    struct Failure {
        code: String,
        message: String,
        status: Option<f64>,
    }

    fn decode_failure(line: &str) -> Option<Failure> {
        let value: Value = serde_json::from_str(line).ok()?;
        if value.get("schemaVersion")? != &json!(1) {
            return None;
        }
        let error = value.get("error")?.as_object()?;
        let status = match error.get("status")? {
            Value::Null => None,
            Value::Number(number) => Some(number.as_f64()?),
            _ => return None,
        };
        Some(Failure {
            code: error.get("code")?.as_str()?.to_owned(),
            message: error.get("message")?.as_str()?.to_owned(),
            status,
        })
    }

    fn cli_failure(output: &str) -> Option<Failure> {
        let mut candidates = vec![js_trim(output)];
        let mut lines: Vec<&str> = split_lines(output).collect();
        lines.reverse();
        candidates.extend(lines);
        candidates
            .into_iter()
            .find_map(|line| decode_failure(js_trim(line)))
    }

    pub(super) fn parse_auth(input: &AuthInput) -> Auth {
        if input.exit_code == 0
            && let Some(username) = decode_auth(&input.stdout)
        {
            return provider_auth("authenticated", Some(&username), Some(AUTH_HOST), None);
        }
        if let Some(failure) = cli_failure(&input.stderr).or_else(|| cli_failure(&input.stdout)) {
            let status =
                if failure.code == "AUTHENTICATION_REQUIRED" || failure.status == Some(401.0) {
                    "unauthenticated"
                } else {
                    "unknown"
                };
            return provider_auth(status, None, Some(AUTH_HOST), Some(&failure.message));
        }
        provider_auth(
            "unknown",
            None,
            Some(AUTH_HOST),
            Some(&format!(
                "GitCafe authentication status could not be read. Run `cafe auth login --host https://{AUTH_HOST}/api`."
            )),
        )
    }

    pub(super) async fn probe(cwd: &Path, settings: &Map<String, Value>) -> Item {
        let token = require_secret_literal(
            host_settings(settings, "gitcafe").and_then(|s| s.get("token")),
            settings,
        );
        let process_env = match &token {
            Ok(token) if !token.is_empty() => vec![("CAFE_TOKEN".into(), token.clone())],
            _ => Vec::new(),
        };
        let mut auth_args = vec![
            "--host".to_owned(),
            format!("https://{AUTH_HOST}/api"),
            "--no-input".to_owned(),
            "--no-update-check".to_owned(),
        ];
        auth_args.extend(strings(&["auth", "status", "--json"]));
        let spec = CliSpec {
            kind: "gitcafe",
            label: "GitCafe",
            executable: "cafe",
            version_args: strings(&["--version"]),
            rejected_version_means_missing: false,
            auth_args,
            auth_retry_args: Vec::new(),
            probe_env: None,
            process_env,
            timeout_ms: DEFAULT_PROBE_TIMEOUT_MS,
            install_hint: format!(
                "Install the GitCafe CLI with `bun install -g @gitcafe/cli`, then run `cafe auth login --host https://{AUTH_HOST}/api`, save a token in Settings, or set CAFE_TOKEN on the server."
            ),
            parse_auth: Box::new(parse_auth),
        };
        let (item, _) = probe_provider(&spec, cwd).await;
        match token {
            Ok(_) => item,
            Err(message) => Item {
                auth: provider_auth("unauthenticated", None, Some(AUTH_HOST), Some(&message)),
                ..item
            },
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Forgejo / Gitea

mod forgejo {
    use super::*;

    pub(super) const INSTALL_HINT: &str = "Install `fj` 0.6 or later from https://codeberg.org/forgejo-contrib/forgejo-cli and run `fj --host <server-url> auth add-token`, or install `gt` 2.0 or later from https://gitea.com/gitea/cli and run `gt auth login --host <server-url>` for each Forgejo or Gitea server.";
    const GT_ACCOUNT_FIELDS: &str = "host,user,active";
    const NO_DEFAULT_GT_SERVER: &str = "Several gt servers are signed in and gt's default server has no account. Choose one with `gt config set default_host <server-url>`.";

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct Remote {
        pub host: String,
        pub hostname: String,
        pub ssh: bool,
        pub path: String,
    }

    static URL_REMOTE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:https?|ssh)://").expect("valid"));
    static SCP_REMOTE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:[^@/]+@)?([^:/]+):([^/].*)$").expect("valid"));
    static HTTP_REMOTE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^http://").expect("valid"));

    fn strip_git_suffix(path: &str) -> String {
        path.strip_suffix(".git").unwrap_or(path).to_owned()
    }

    /// `parseForgejoRemote`.
    pub(super) fn parse_remote(value: &str) -> Option<Remote> {
        if URL_REMOTE.is_match(value) {
            let url = url::Url::parse(value).ok()?;
            let hostname = url.host_str().unwrap_or_default().to_lowercase();
            let host = match url.port() {
                Some(port) => format!("{hostname}:{port}"),
                None => hostname.clone(),
            };
            return Some(Remote {
                host,
                hostname,
                ssh: url.scheme() == "ssh",
                path: strip_git_suffix(url.path().trim_matches('/')),
            });
        }
        let captures = SCP_REMOTE.captures(value)?;
        let host = captures.get(1)?.as_str().to_lowercase();
        Some(Remote {
            hostname: host.clone(),
            host,
            ssh: true,
            path: strip_git_suffix(captures.get(2)?.as_str()),
        })
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct Login {
        pub name: String,
        pub url: String,
        pub ssh_host: Option<String>,
        pub user: String,
        pub default: bool,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct GtAccount {
        pub host: String,
        pub user: String,
        pub active: bool,
        pub verified: Option<bool>,
        pub error: Option<String>,
    }

    /// `parseGtAccounts`: `None` for anything but gt's JSON.
    pub(super) fn parse_gt_accounts(raw: &str) -> Option<Vec<GtAccount>> {
        let value: Value = serde_json::from_str(raw).ok()?;
        value
            .as_array()?
            .iter()
            .map(|entry| {
                let entry = entry.as_object()?;
                let verified = match entry.get("verified") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_bool()?),
                };
                let error = match entry.get("error") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(value.as_str()?.to_owned()),
                };
                Some(GtAccount {
                    host: entry.get("host")?.as_str()?.to_owned(),
                    user: entry.get("user")?.as_str()?.to_owned(),
                    active: entry.get("active")?.as_bool()?,
                    verified,
                    error,
                })
            })
            .collect()
    }

    pub(super) fn parse_logins(raw: &str) -> Vec<Login> {
        parse_gt_accounts(raw)
            .unwrap_or_default()
            .into_iter()
            .map(|account| Login {
                name: account.user.clone(),
                url: account.host,
                ssh_host: None,
                user: account.user,
                default: account.active,
            })
            .collect()
    }

    /// `defaultGtLogin`.
    pub(super) fn default_gt_login<'a>(
        logins: &'a [Login],
        default_host: &str,
    ) -> Option<&'a Login> {
        let server = |url: &str| url.trim_end_matches('/').to_lowercase();
        let on_default: Vec<&Login> = logins
            .iter()
            .filter(|login| server(&login.url) == server(default_host))
            .collect();
        let candidates: Vec<&Login> = if on_default.is_empty() {
            logins.iter().collect()
        } else {
            on_default
        };
        let servers: HashSet<String> = candidates.iter().map(|l| server(&l.url)).collect();
        if servers.len() != 1 {
            return None;
        }
        candidates
            .iter()
            .find(|login| login.default)
            .or(candidates.first())
            .copied()
    }

    /// `matchForgejoLogin` (without `requestedHost` or `hostOnly`, which discovery never passes).
    pub(super) fn match_login(logins: &[Login], remote: &Remote) -> Option<Login> {
        let mut matches: Vec<(String, Login)> = Vec::new();
        for login in logins {
            let Some(url) = parse_remote(&login.url) else {
                continue;
            };
            let ssh_host = login.ssh_host.as_deref().map(str::to_lowercase);
            let accepted = if remote.ssh {
                ssh_host.as_deref() == Some(remote.host.as_str())
                    || ssh_host.as_deref() == Some(remote.hostname.as_str())
                    || url.hostname == remote.hostname
            } else {
                url.host == remote.host
                    && (url.path.is_empty()
                        || remote.path == url.path
                        || remote.path.starts_with(&format!("{}/", url.path)))
            };
            if !accepted {
                continue;
            }
            let key = format!("{}\n{}", login.url, login.name);
            match matches.iter_mut().find(|(existing, _)| *existing == key) {
                Some(slot) => slot.1 = login.clone(),
                None => matches.push((key, login.clone())),
            }
        }
        let mut matches: Vec<Login> = matches.into_iter().map(|(_, login)| login).collect();
        if !remote.ssh && !remote.path.is_empty() {
            let depth = |login: &Login| parse_remote(&login.url).map_or(0, |r| r.path.len());
            if let Some(deepest) = matches.iter().map(depth).max() {
                matches.retain(|login| depth(login) == deepest);
            }
        }
        if matches.len() == 1 {
            return matches.pop();
        }
        let urls: HashSet<&str> = matches.iter().map(|l| l.url.as_str()).collect();
        if urls.len() == 1 {
            matches.iter().find(|l| l.default).cloned()
        } else {
            None
        }
    }

    /// `gtAuth`.
    pub(super) fn gt_auth(input: &AuthInput, default_host: Option<&str>) -> Auth {
        let Some(accounts) = parse_gt_accounts(&input.stdout) else {
            return provider_auth(
                "unknown",
                None,
                None,
                Some(
                    &first_safe_auth_line(&combined_auth_output(input))
                        .unwrap_or_else(|| "Could not read gt's accounts.".into()),
                ),
            );
        };
        let logins = parse_logins(&input.stdout);
        let chosen = default_host.and_then(|host| default_gt_login(&logins, host));
        if default_host.is_some() && chosen.is_none() && !accounts.is_empty() {
            return provider_auth("unknown", None, None, Some(NO_DEFAULT_GT_SERVER));
        }
        let account = match chosen {
            Some(chosen) => accounts
                .iter()
                .find(|a| a.host == chosen.url && a.user == chosen.user),
            None => accounts
                .iter()
                .find(|a| a.active && a.verified == Some(true))
                .or_else(|| accounts.iter().find(|a| a.active))
                .or(accounts.first()),
        };
        let Some(account) = account else {
            return provider_auth(
                "unauthenticated",
                None,
                None,
                Some("Run `gt auth login` to authenticate a Forgejo or Gitea server."),
            );
        };
        let status = if account.verified == Some(true) {
            "authenticated"
        } else if account
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with("cannot reach"))
        {
            "unknown"
        } else {
            "unauthenticated"
        };
        provider_auth(
            status,
            Some(&account.user),
            parse_remote(&account.host).map(|r| r.host).as_deref(),
            account.error.as_deref(),
        )
    }

    fn keys_paths() -> Vec<PathBuf> {
        let home = home_directory();
        if cfg!(target_os = "macos") {
            return ["forgejo-cli", "Cyborus"]
                .iter()
                .map(|organization| {
                    home.join("Library")
                        .join("Application Support")
                        .join(format!("{organization}.forgejo-cli"))
                        .join("keys.json")
                })
                .collect();
        }
        let data_home = env_value("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".local").join("share"));
        vec![data_home.join("forgejo-cli").join("keys.json")]
    }

    pub(super) struct Keys {
        /// Host to token, in file order.
        pub hosts: Vec<(String, String)>,
        pub aliases: Vec<(String, String)>,
    }

    pub(super) fn parse_keys(raw: &str) -> Option<Keys> {
        let value: Value = serde_json::from_str(raw).ok()?;
        let object = value.as_object()?;
        let hosts = object
            .get("hosts")?
            .as_object()?
            .iter()
            .map(|(host, entry)| {
                let entry = entry.as_object()?;
                let kind = entry.get("type")?.as_str()?;
                if kind != "Application" && kind != "OAuth" {
                    return None;
                }
                Some((host.clone(), entry.get("token")?.as_str()?.to_owned()))
            })
            .collect::<Option<Vec<_>>>()?;
        let aliases = match object.get("aliases") {
            None => Vec::new(),
            Some(aliases) => aliases
                .as_object()?
                .iter()
                .map(|(alias, target)| Some((alias.clone(), target.as_str()?.to_owned())))
                .collect::<Option<Vec<_>>>()?,
        };
        Some(Keys { hosts, aliases })
    }

    /// `readKeys`; the error is the `ForgejoCliError` detail.
    fn read_keys() -> Result<Keys, &'static str> {
        for path in keys_paths() {
            match std::fs::metadata(&path) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err("Could not read fj authentication storage."),
            }
            let raw = std::fs::read_to_string(&path)
                .map_err(|_| "Could not read fj authentication storage.")?;
            return parse_keys(&raw)
                .ok_or("fj authentication storage is invalid. Authenticate again with fj.");
        }
        Ok(Keys {
            hosts: Vec::new(),
            aliases: Vec::new(),
        })
    }

    pub(super) fn public_logins(keys: &Keys, remote_url: Option<&str>) -> Vec<Login> {
        let remote = remote_url.and_then(parse_remote);
        let mut logins = Vec::new();
        for (host, _) in &keys.hosts {
            let Some(url) = parse_remote(&format!("https://{host}")) else {
                continue;
            };
            if !url.path.is_empty() {
                continue;
            }
            let http = remote.as_ref().is_some_and(|remote| {
                !remote.ssh
                    && remote.host == url.host
                    && HTTP_REMOTE.is_match(remote_url.unwrap_or_default())
            });
            let scheme = if http { "http" } else { "https" };
            let login = Login {
                name: host.clone(),
                url: format!("{scheme}://{host}"),
                ssh_host: None,
                user: String::new(),
                default: false,
            };
            let aliases: Vec<Login> = keys
                .aliases
                .iter()
                .filter(|(_, target)| target == host)
                .map(|(alias, _)| Login {
                    ssh_host: Some(alias.clone()),
                    ..login.clone()
                })
                .collect();
            if aliases.is_empty() {
                logins.push(login);
            } else {
                logins.extend(aliases);
            }
        }
        logins
    }

    /// `ForgejoCli.execute` failure detail.
    fn execute_detail(error: &ProcessError) -> &'static str {
        match error {
            ProcessError::Spawn { .. } => {
                "Install Forgejo CLI (`fj` 0.6 or later) or Gitea CLI (`gt` 2.0 or later) and retry."
            }
            ProcessError::Exit { message, .. } if message.ends_with("Authentication failed.") => {
                "Authenticate this server with `fj auth login`, `fj auth add-token`, or `gt auth login`."
            }
            _ => "Forgejo CLI command failed.",
        }
    }

    async fn execute_fj(cwd: &Path, args: &[&str]) -> Result<AuthInput, ProcessError> {
        run(Run {
            operation: "ForgejoCli.execute",
            command: "fj",
            args: &strings(args),
            cwd,
            env: &[],
            allow_non_zero_exit: false,
            timeout_ms: 30_000,
            append_truncation_marker: false,
        })
        .await
    }

    /// `listLogins` for fj; the error is the `ForgejoCliError` detail.
    async fn list_fj_logins(cwd: &Path, remote_url: &str) -> Result<Vec<Login>, String> {
        match read_keys() {
            Ok(keys) => Ok(public_logins(
                &keys,
                Some(remote_url).filter(|u| !u.is_empty()),
            )),
            Err(detail) => match execute_fj(cwd, &["version"]).await {
                Err(ProcessError::Spawn { .. }) => Ok(Vec::new()),
                _ => Err(detail.to_owned()),
            },
        }
    }

    /// `ForgejoCli.getAccount`: the login of the account fj's stored token belongs to.
    async fn get_account(cwd: &Path, base_url: &str) -> Result<String, String> {
        let logins = list_fj_logins(cwd, base_url).await?;
        let login = logins
            .into_iter()
            .find(|l| l.url.trim_end_matches('/') == base_url.trim_end_matches('/'))
            .ok_or("fj has no credentials for this server.")?;
        read_keys()?;
        // fj owns OAuth renewal, and reads the cwd repository even with --host.
        execute_fj(&home_directory(), &["--host", &login.url, "whoami"])
            .await
            .map_err(|error| execute_detail(&error).to_owned())?;
        let token = read_keys()?
            .hosts
            .into_iter()
            .find(|(host, _)| *host == login.name)
            .map(|(_, token)| token)
            .filter(|token| !token.is_empty())
            .ok_or("fj has no credentials for this server. Authenticate again with fj.")?;
        let client = http_client(Duration::from_secs(30)).ok_or("Forgejo API request failed.")?;
        let response = client
            .get(format!("{}/api/v1/user", login.url.trim_end_matches('/')))
            .header("Authorization", format!("token {token}"))
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    "Forgejo API request timed out.".to_owned()
                } else {
                    "Forgejo API request failed.".to_owned()
                }
            })?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|_| "Forgejo returned an oversized or invalid response.")?;
        if !(200..300).contains(&status) {
            return Err(if status == 404 {
                "Forgejo repository or pull request was not found.".into()
            } else if body.is_empty() {
                format!(
                    "Forgejo API request failed (HTTP {status}). Check this server's fj credentials and permissions."
                )
            } else {
                format!("Forgejo API request failed (HTTP {status}): {body}")
            });
        }
        serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|user| user.get("login")?.as_str().map(str::to_owned))
            .filter(|login| !js_trim(login).is_empty())
            .ok_or_else(|| "Forgejo returned an invalid account response.".into())
    }

    fn gt_spec() -> CliSpec {
        CliSpec {
            kind: "forgejo",
            label: "Forgejo / Gitea",
            executable: "gt",
            // Graphite's CLI is also `gt`; it answers `--version` but rejects `version`.
            version_args: strings(&["version"]),
            rejected_version_means_missing: true,
            auth_args: vec![
                "auth".into(),
                "status".into(),
                "--verify".into(),
                "--json".into(),
                format!("{GT_ACCOUNT_FIELDS},verified,error"),
            ],
            auth_retry_args: Vec::new(),
            probe_env: None,
            process_env: Vec::new(),
            timeout_ms: DEFAULT_PROBE_TIMEOUT_MS,
            install_hint: INSTALL_HINT.into(),
            parse_auth: Box::new(|input| gt_auth(input, None)),
        }
    }

    pub(super) async fn probe(cwd: &Path) -> Item {
        let remote_url = run(Run {
            operation: "source-control.discovery.remote",
            command: "git",
            args: &strings(&["remote", "get-url", "origin"]),
            cwd,
            env: &[],
            allow_non_zero_exit: true,
            timeout_ms: 5_000,
            append_truncation_marker: false,
        })
        .await
        .map(|output| js_trim(&output.stdout).to_owned())
        .unwrap_or_default();
        let credentials = list_fj_logins(cwd, &remote_url).await;
        let credentials_failed = credentials.is_err();
        let logins = credentials.unwrap_or_default();
        let login = parse_remote(&remote_url)
            .and_then(|remote| match_login(&logins, &remote))
            .or_else(|| logins.iter().find(|l| l.default).cloned())
            .or_else(|| logins.first().cloned());

        let login_for_parse = login.clone();
        let fj_spec = CliSpec {
            executable: "fj",
            version_args: strings(&["version"]),
            rejected_version_means_missing: false,
            auth_args: match &login {
                Some(login) => vec!["--host".into(), login.url.clone(), "whoami".into()],
                None => strings(&["auth", "list"]),
            },
            parse_auth: Box::new(move |result| {
                let host = login_for_parse
                    .as_ref()
                    .and_then(|l| parse_remote(&l.url))
                    .map(|r| r.host);
                if credentials_failed {
                    provider_auth(
                        "unknown",
                        None,
                        None,
                        Some(
                            "Could not read fj authentication storage. Authenticate again with fj.",
                        ),
                    )
                } else if let Some(login) =
                    login_for_parse.as_ref().filter(|_| result.exit_code == 0)
                {
                    provider_auth("authenticated", Some(&login.user), host.as_deref(), None)
                } else if let Some(login) = login_for_parse
                    .as_ref()
                    .filter(|_| result.stderr.contains("error sending request for url"))
                {
                    provider_auth(
                        "unknown",
                        None,
                        host.as_deref(),
                        Some(&format!(
                            "Could not reach {} to verify the fj login.",
                            login.url
                        )),
                    )
                } else {
                    provider_auth(
                        "unauthenticated",
                        None,
                        None,
                        Some(
                            "Authenticate this server with `fj --host <server-url> auth add-token`. For a server under a URL subpath, such as `https://example.com/forgejo`, use `gt auth login` instead.",
                        ),
                    )
                }
            }),
            ..gt_spec()
        };
        let (fj, _) = probe_provider(&fj_spec, &home_directory()).await;
        if fj.available && (login.is_some() || credentials_failed) {
            if let Some(login) = login.filter(|_| fj.auth.status == "authenticated") {
                let host = parse_remote(&login.url).map(|r| r.host);
                let auth = match get_account(cwd, &login.url).await {
                    Ok(account) => {
                        provider_auth("authenticated", Some(&account), host.as_deref(), None)
                    }
                    Err(detail) => provider_auth("unknown", None, host.as_deref(), Some(&detail)),
                };
                return Item { auth, ..fj };
            }
            return fj;
        }

        let (gt, accounts) = probe_provider(&gt_spec(), cwd).await;
        let fj_absent = !fj.available && fj.install_hint == INSTALL_HINT;
        if !gt.available {
            return if fj_absent { gt } else { fj };
        }
        let Some(accounts) = accounts else {
            return gt;
        };
        let servers: HashSet<String> = parse_logins(&accounts.stdout)
            .into_iter()
            .map(|l| l.url)
            .collect();
        if servers.len() < 2 {
            return gt;
        }
        let default_host = run(Run {
            operation: "source-control.discovery.default-host",
            command: "gt",
            args: &strings(&["config", "get", "default_host"]),
            cwd,
            env: &[],
            allow_non_zero_exit: true,
            timeout_ms: 5_000,
            append_truncation_marker: false,
        })
        .await
        .ok()
        .filter(|output| output.exit_code == 0)
        .map(|output| js_trim(&output.stdout).to_owned())
        .unwrap_or_default();
        Item {
            auth: gt_auth(&accounts, Some(&default_host)),
            ..gt
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Bitbucket

mod bitbucket {
    use super::*;

    const HOST: &str = "bitbucket.org";
    static HEADER_SAFE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\x21-\x7e]+$").expect("valid"));

    #[derive(Debug, PartialEq)]
    pub(super) enum Credential {
        AccessToken(String),
        ApiToken { email: String, api_token: String },
    }

    fn credential_from(access_token: &str, email: &str, api_token: &str) -> Option<Credential> {
        if HEADER_SAFE.is_match(access_token) {
            return Some(Credential::AccessToken(access_token.to_owned()));
        }
        (HEADER_SAFE.is_match(email) && HEADER_SAFE.is_match(api_token)).then(|| {
            Credential::ApiToken {
                email: email.to_owned(),
                api_token: api_token.to_owned(),
            }
        })
    }

    /// `resolveCredential`: settings first, then `T3CODE_BITBUCKET_*`.
    fn resolve_credential(settings: &Map<String, Value>) -> Result<Option<Credential>, String> {
        let saved = host_settings(settings, "bitbucket");
        let field = |name: &str| saved.and_then(|s| s.get(name));
        let access_token = require_secret_literal(field("accessToken"), settings)?;
        let api_token = if HEADER_SAFE.is_match(&access_token) {
            String::new()
        } else {
            require_secret_literal(field("apiToken"), settings)?
        };
        let email = field("email")
            .and_then(Value::as_str)
            .map(js_trim)
            .unwrap_or_default();
        Ok(
            credential_from(&access_token, email, &api_token).or_else(|| {
                credential_from(
                    &env_value("T3CODE_BITBUCKET_ACCESS_TOKEN").unwrap_or_default(),
                    &env_value("T3CODE_BITBUCKET_EMAIL").unwrap_or_default(),
                    &env_value("T3CODE_BITBUCKET_API_TOKEN").unwrap_or_default(),
                )
            }),
        )
    }

    pub(super) fn auth_from_credential(credential: Option<&Credential>) -> Auth {
        match credential {
            Some(Credential::AccessToken(_)) => provider_auth(
                "unknown",
                None,
                Some(HOST),
                Some("An access token is configured."),
            ),
            Some(Credential::ApiToken { email, .. }) => provider_auth(
                "unknown",
                Some(email),
                Some(HOST),
                Some("An API token is configured."),
            ),
            None => provider_auth(
                "unauthenticated",
                None,
                Some(HOST),
                Some(
                    "Add a Bitbucket token in Settings → Source control & issues, or set the T3CODE_BITBUCKET_* environment variables on the server.",
                ),
            ),
        }
    }

    async fn user(credential: &Credential) -> Option<String> {
        let base = env_value("T3CODE_BITBUCKET_API_BASE_URL")
            .unwrap_or_else(|| "https://api.bitbucket.org/2.0".into());
        let request = http_client(Duration::from_secs(30))?
            .get(format!("{}/user", base.trim_end_matches('/')));
        let request = match credential {
            Credential::AccessToken(token) => request.bearer_auth(token),
            Credential::ApiToken { email, api_token } => request.basic_auth(email, Some(api_token)),
        };
        let response = request.send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let user: Value = serde_json::from_str(&response.text().await.ok()?).ok()?;
        // Each field is optional, but a present one must be a non-blank string.
        let field = |name: &str| match user.get(name) {
            None => Some(None),
            Some(Value::String(value)) => non_blank(Some(value)).map(Some),
            Some(_) => None,
        };
        let (username, display_name, account_id) = (
            field("username")?,
            field("display_name")?,
            field("account_id")?,
        );
        Some(username.or(display_name).or(account_id).unwrap_or_default())
    }

    async fn probe_auth(settings: &Map<String, Value>) -> Auth {
        let credential = match resolve_credential(settings) {
            Ok(credential) => credential,
            Err(message) => {
                return provider_auth("unauthenticated", None, Some(HOST), Some(&message));
            }
        };
        let Some(credential) = credential else {
            return auth_from_credential(None);
        };
        match user(&credential).await {
            Some(account) => provider_auth("authenticated", Some(&account), Some(HOST), None),
            None => auth_from_credential(Some(&credential)),
        }
    }

    pub(super) async fn probe(settings: &Map<String, Value>) -> Item {
        let auth = tokio::time::timeout(API_PROBE_TIMEOUT, probe_auth(settings))
            .await
            .unwrap_or_else(|_| {
                unknown_auth(Some(
                    "The hosting service did not answer in time. Refresh to try again.",
                ))
            });
        Item {
            kind: "bitbucket",
            label: "Bitbucket",
            executable: None,
            available: true,
            version: None,
            install_hint: "Add a Bitbucket token in Settings → Source control & issues.".into(),
            detail: None,
            auth,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Azure DevOps

mod azure {
    use super::*;

    /// `parseAzureAuth`.
    pub(super) fn parse_auth(input: &AuthInput) -> Auth {
        let account = split_lines(js_trim(&input.stdout)).next().map(js_trim);
        if input.exit_code != 0 {
            return provider_auth(
                "unauthenticated",
                None,
                None,
                Some(
                    &first_safe_auth_line(&combined_auth_output(input))
                        .unwrap_or_else(|| "Run `az login` to authenticate Azure CLI.".into()),
                ),
            );
        }
        match account.filter(|a| !a.is_empty()) {
            Some(account) => {
                provider_auth("authenticated", Some(account), Some("dev.azure.com"), None)
            }
            None => provider_auth(
                "unknown",
                None,
                Some("dev.azure.com"),
                Some("Azure CLI account status could not be parsed."),
            ),
        }
    }

    pub(super) fn spec() -> CliSpec {
        CliSpec {
            kind: "azure-devops",
            label: "Azure DevOps",
            executable: "az",
            version_args: strings(&["--version"]),
            rejected_version_means_missing: false,
            auth_args: strings(&["account", "show", "--query", "user.name", "-o", "tsv"]),
            auth_retry_args: Vec::new(),
            probe_env: None,
            process_env: Vec::new(),
            timeout_ms: 120_000,
            install_hint: "Install the Azure command-line tools (`az`), then enable Azure DevOps support with `az extension add --name azure-devops`.".into(),
            parse_auth: Box::new(parse_auth),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(stdout: &str, stderr: &str, exit_code: i32) -> AuthInput {
        AuthInput {
            stdout: stdout.into(),
            stderr: stderr.into(),
            exit_code,
        }
    }

    #[test]
    fn first_line_strips_ansi_and_blank_lines() {
        assert_eq!(
            first_non_empty_line("\n  \x1b[1mgh version 2.1\x1b[0m\nmore"),
            Some("gh version 2.1".into())
        );
        assert_eq!(first_non_empty_line(" \r\n "), None);
    }

    #[test]
    fn safe_auth_lines_skip_tokens_and_find_hosts() {
        let text = "  - Token: gho_secret\n✓ gitlab.example.com:8443\nLogged in";
        assert_eq!(
            first_safe_auth_line(text),
            Some("✓ gitlab.example.com:8443".into())
        );
        assert_eq!(parse_cli_host(text), Some("gitlab.example.com:8443".into()));
    }

    #[test]
    fn github_auth_picks_the_active_account_and_lists_all() {
        let stdout = r#"{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"octo","tokenSource":"keyring"},{"state":"error","error":"bad","active":false,"host":"github.com","login":"old"}]}}"#;
        let auth = github::parse_auth(&input(stdout, "", 0), &github::Settings::default());
        assert_eq!(auth.status, "authenticated");
        assert_eq!(auth.account.as_deref(), Some("octo"));
        assert_eq!(auth.host.as_deref(), Some("github.com"));
        assert_eq!(auth.detail, None);
        assert_eq!(
            Value::Array(auth.accounts.unwrap()),
            json!([
                {"host": "github.com", "account": "octo", "active": true, "authenticated": true},
                {"host": "github.com", "account": "old", "active": false, "authenticated": false, "error": "bad"},
            ])
        );
    }

    #[test]
    fn github_auth_respects_disabled_hosts_and_env_tokens() {
        let stdout = r#"{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"octo","tokenSource":"GH_TOKEN"}]}}"#;
        let auth = github::parse_auth(&input(stdout, "", 0), &github::Settings::default());
        assert_eq!(
            auth.detail.as_deref(),
            Some(
                "Using GH_TOKEN from the server environment; it overrides the account chosen in Settings."
            )
        );
        let mut settings = github::Settings::default();
        settings.hosts.insert(
            "github.com".into(),
            github::HostChoice {
                account: None,
                enabled: false,
            },
        );
        let auth = github::parse_auth(&input(stdout, "", 0), &settings);
        assert_eq!(auth.status, "unauthenticated");
        assert_eq!(auth.host.as_deref(), Some("github.com"));
    }

    #[test]
    fn github_auth_without_json() {
        let old = github::parse_auth(
            &input("", "unknown flag: --json\nUsage", 1),
            &github::Settings::default(),
        );
        assert_eq!(old.status, "unknown");
        assert!(old.accounts.is_none());
        let signed_out = github::parse_auth(
            &input("", "You are not logged into any GitHub hosts.", 1),
            &github::Settings::default(),
        );
        assert_eq!(signed_out.status, "unauthenticated");
        assert_eq!(
            signed_out.detail.as_deref(),
            Some("You are not logged into any GitHub hosts.")
        );
        let empty = github::parse_auth(
            &input(r#"{"hosts":{}}"#, "", 1),
            &github::Settings::default(),
        );
        assert_eq!(empty.status, "unauthenticated");
        assert_eq!(empty.accounts, Some(Vec::new()));
    }

    #[test]
    fn gitlab_auth_reads_host_blocks() {
        let text = "gitlab.com\n  ✓ Logged in to gitlab.com as alice (/home/a/.config/glab-cli/config.yml)\n  ✓ Token: ****\n";
        let auth = gitlab::parse_auth(&input("", text, 0));
        assert_eq!(auth.status, "authenticated");
        assert_eq!(auth.account.as_deref(), Some("alice"));
        assert_eq!(auth.host.as_deref(), Some("gitlab.com"));
        let out = gitlab::parse_auth(&input(
            "",
            "gitlab.com\n  x gitlab.com: not authenticated",
            1,
        ));
        assert_eq!(out.status, "unauthenticated");
        assert_eq!(out.host.as_deref(), Some("gitlab.com"));
        assert_eq!(out.detail.as_deref(), Some("gitlab.com"));
    }

    #[test]
    fn origin_auth() {
        let auth = origin::parse_auth(&input(
            r#"{"authenticated":true,"account":{"email":"a@b.c"}}"#,
            "",
            0,
        ));
        assert_eq!(auth.status, "authenticated");
        assert_eq!(auth.account.as_deref(), Some("a@b.c"));
        let expired = origin::parse_auth(&input(
            r#"{"authenticated":true,"tokenValid":false}"#,
            "",
            0,
        ));
        assert_eq!(expired.status, "unauthenticated");
        assert_eq!(origin::parse_auth(&input("nope", "", 0)).status, "unknown");
    }

    #[test]
    fn gitcafe_auth() {
        let ok = gitcafe::parse_auth(&input(
            r#"{"schemaVersion":1,"data":{"host":"git.cafe","username":" bob "}}"#,
            "",
            0,
        ));
        assert_eq!(ok.account.as_deref(), Some("bob"));
        let refused = gitcafe::parse_auth(&input(
            "",
            "noise\n{\"schemaVersion\":1,\"error\":{\"code\":\"X\",\"message\":\"Sign in\",\"status\":401}}",
            1,
        ));
        assert_eq!(refused.status, "unauthenticated");
        assert_eq!(refused.detail.as_deref(), Some("Sign in"));
        let unknown = gitcafe::parse_auth(&input("", "", 1));
        assert_eq!(unknown.status, "unknown");
        assert_eq!(unknown.host.as_deref(), Some("git.cafe"));
    }

    #[test]
    fn gt_auth_variants() {
        let stdout = r#"[{"host":"https://codeberg.org","user":"me","active":true,"verified":true},{"host":"https://gitea.com","user":"me2","active":false,"verified":false,"error":"cannot reach server"}]"#;
        let auth = forgejo::gt_auth(&input(stdout, "", 0), None);
        assert_eq!(auth.status, "authenticated");
        assert_eq!(auth.host.as_deref(), Some("codeberg.org"));
        let several = forgejo::gt_auth(&input(stdout, "", 0), Some(""));
        assert_eq!(several.status, "unknown");
        let chosen = forgejo::gt_auth(&input(stdout, "", 0), Some("https://gitea.com/"));
        assert_eq!(chosen.status, "unknown");
        assert_eq!(chosen.account.as_deref(), Some("me2"));
        assert_eq!(
            forgejo::gt_auth(&input("[]", "", 0), None).status,
            "unauthenticated"
        );
        assert_eq!(
            forgejo::gt_auth(&input("graphite", "", 0), None)
                .detail
                .as_deref(),
            Some("graphite")
        );
    }

    #[test]
    fn forgejo_remote_and_login_matching() {
        let remote = forgejo::parse_remote("git@codeberg.org:me/repo.git").unwrap();
        assert_eq!(remote.host, "codeberg.org");
        assert!(remote.ssh);
        assert_eq!(remote.path, "me/repo");
        let https = forgejo::parse_remote("https://Example.com:3000/git/me/repo.git").unwrap();
        assert_eq!(https.host, "example.com:3000");
        assert_eq!(https.path, "git/me/repo");
        let keys = forgejo::parse_keys(
            r#"{"hosts":{"codeberg.org":{"type":"Application","token":"t"}},"aliases":{"cb":"codeberg.org"}}"#,
        )
        .unwrap();
        let logins = forgejo::public_logins(&keys, Some("https://codeberg.org/me/repo"));
        assert_eq!(logins.len(), 1);
        assert_eq!(logins[0].ssh_host.as_deref(), Some("cb"));
        let matched = forgejo::match_login(
            &logins,
            &forgejo::parse_remote("https://codeberg.org/me/repo").unwrap(),
        );
        assert_eq!(matched.map(|l| l.url), Some("https://codeberg.org".into()));
        assert!(forgejo::parse_keys(r#"{"hosts":{"x":{"type":"Other","token":"t"}}}"#).is_none());
    }

    #[test]
    fn azure_auth() {
        let auth = azure::parse_auth(&input("me@example.com\n", "", 0));
        assert_eq!(auth.account.as_deref(), Some("me@example.com"));
        let out = azure::parse_auth(&input("", "ERROR: Please run 'az login'", 1));
        assert_eq!(out.detail.as_deref(), Some("ERROR: Please run 'az login'"));
        assert_eq!(azure::parse_auth(&input("", "", 0)).status, "unknown");
    }

    #[test]
    fn bitbucket_without_credentials_is_unauthenticated() {
        assert_eq!(
            bitbucket::auth_from_credential(None).to_json(),
            json!({
                "status": "unauthenticated",
                "account": {"_tag": "None"},
                "host": {"_tag": "Some", "value": "bitbucket.org"},
                "detail": {"_tag": "Some", "value": "Add a Bitbucket token in Settings → Source control & issues, or set the T3CODE_BITBUCKET_* environment variables on the server."},
            })
        );
    }

    #[test]
    fn unresolved_secret_reference_names_the_provider() {
        let settings = json!({"secretProviders": {"op": {"label": " 1Password "}}});
        let settings = settings.as_object().unwrap();
        let reference = json!({"provider": "op", "reference": "op://x"});
        assert_eq!(
            require_secret_literal(Some(&reference), settings),
            Err("Could not read the credential from the secret provider \"1Password\". Unlock or fix it in Settings, then try again.".into())
        );
        assert_eq!(
            require_secret_literal(Some(&json!(" tok ")), settings),
            Ok("tok".into())
        );
    }

    #[test]
    fn probe_failure_hints() {
        let args = strings(&["version"]);
        let exit = ProcessError::Exit {
            message: String::new(),
            code: 2,
        };
        assert_eq!(
            failed_probe_hint("gt", &args, true, "install", &exit),
            "install"
        );
        assert_eq!(
            failed_probe_hint("fj", &args, false, "install", &exit),
            "`fj version` exited with status 2. Check the `fj` that the server's PATH resolves."
        );
    }

    #[tokio::test]
    #[ignore = "spawns the host's real CLIs; compare with Node by hand"]
    async fn print_discovery() {
        let cwd = std::env::current_dir().unwrap();
        let result = discover(&cwd, &Map::new()).await;
        println!("{}", serde_json::to_string(&result).unwrap());
    }
}
