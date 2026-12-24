//! The private home an Antigravity instance runs with (`antigravityAuthSupport.ts`): its own
//! sign-in and hooks, the user's own skills, rules and MCP servers linked in, the environment and
//! arguments agy starts with, and the Google links it asks to open.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::orchestration::str_field;

/// The hidden command agy starts instead of a browser; it prints the link for T3.
pub(crate) const BROWSER_COMMAND: &str = "__antigravity-browser";
const BROWSER_MARKER: &str = "__T3_ANTIGRAVITY_AUTH_URL__";
const STDOUT_PREFIX: &str = "Open the following link to authenticate the ACP server: ";
pub(crate) const SIGN_IN_REQUIRED: &str = "Sign in to Antigravity in Settings before you continue.";
/// Where `agy acp --login` sends Google; the page shows a code the user pastes back.
const CODE_REDIRECT: &str = "https://antigravity.google/oauth-callback";
const MAX_URL: usize = 16_384;

/// What the server's own environment must not decide for an instance.
const REMOVED: [&str; 18] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GCLOUD_PROJECT",
    "CLOUDSDK_CORE_PROJECT",
    "AGY_ACP_CCPA_PROJECT",
    "AGY_ACP_ENABLE_OAUTH",
    "GEMINI_HOME",
    "AGY_ACP_FORCE_FILE_STORAGE",
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "BROWSER",
    "PYTHONUNBUFFERED",
    "ELECTRON_RUN_AS_NODE",
    "CHROME_CRASHPAD_PIPE_NAME",
];

pub(crate) type Env = Vec<(String, String)>;

/// `AntigravityAuthConfig`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Auth {
    pub method: String,
    pub api_key: String,
    pub gcp_project: String,
    pub gcp_location: String,
}

impl Auth {
    pub(crate) fn of(config: &Value) -> Self {
        let field = |key: &str| str_field(config, key).unwrap_or_default().trim().to_owned();
        let method = field("authMethod");
        Self {
            method: if method.is_empty() {
                "oauth-personal".to_owned()
            } else {
                method
            },
            api_key: field("apiKey"),
            gcp_project: field("gcpProject"),
            gcp_location: field("gcpLocation"),
        }
    }

    pub(crate) fn uses_browser(&self) -> bool {
        matches!(self.method.as_str(), "oauth-personal" | "oauth-business")
    }

    pub(crate) fn label(&self) -> &'static str {
        match self.method.as_str() {
            "oauth-business" => "Gemini Enterprise",
            "gemini-api-key" => "Gemini API key",
            "agent-platform" => "Agent Platform",
            _ => "Google account",
        }
    }

    /// `antigravityAuthConfigIssue`: what the settings still lack.
    pub(crate) fn issue(&self) -> Option<&'static str> {
        let project = !self.gcp_project.is_empty() && !self.gcp_location.is_empty();
        match self.method.as_str() {
            "oauth-business" if !project => Some(
                "Gemini Enterprise needs a GCP project and location in the Antigravity provider settings.",
            ),
            "gemini-api-key" if self.api_key.is_empty() => {
                Some("Enter a Gemini API key in the Antigravity provider settings.")
            }
            "agent-platform" if self.api_key.is_empty() && !project => Some(
                "Agent Platform needs an API key, or a GCP project and location, in the Antigravity provider settings.",
            ),
            _ => None,
        }
    }

    /// `auth.type` names the method so that agy's own logout clears only its credentials.
    fn settings(&self) -> String {
        let mut settings = json!({"auth": {"type": self.method}});
        for (key, value) in [
            ("project", &self.gcp_project),
            ("location", &self.gcp_location),
        ] {
            if !value.is_empty() {
                settings["gcp"][key] = json!(value);
            }
        }
        format!("{settings}\n")
    }
}

pub(super) fn value<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn set(env: &mut Env, name: &str, value: &str) {
    env.retain(|(key, _)| key != name);
    env.push((name.to_owned(), value.to_owned()));
}

fn without_removed(base: &Env) -> Env {
    base.iter()
        .filter(|(key, _)| !REMOVED.contains(&key.to_uppercase().as_str()))
        .cloned()
        .collect()
}

/// agy's Python looks for certificates at paths this distribution may lack.
fn add_certificates(env: &mut Env, base: &Env) {
    if !cfg!(target_os = "linux")
        || value(base, "SSL_CERT_FILE").is_some()
        || value(base, "SSL_CERT_DIR").is_some()
    {
        return;
    }
    let bundle = value(base, "NIX_SSL_CERT_FILE")
        .into_iter()
        .chain([
            "/etc/ssl/certs/ca-bundle.crt",
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/cert.pem",
        ])
        .find(|path| Path::new(path).is_absolute() && Path::new(path).exists())
        .map(str::to_owned);
    if let Some(bundle) = bundle {
        set(env, "SSL_CERT_FILE", &bundle);
    }
}

/// Without a sign-in of its own agy believes it runs over SSH, and keeps the Google sign-in in a
/// file of this profile instead of the keyring entry every profile shares.
fn over_ssh(env: &mut Env, base: &Env) {
    let connection = value(base, "SSH_CONNECTION").filter(|value| !value.is_empty());
    let connection = connection.unwrap_or("127.0.0.1 0 127.0.0.1 0").to_owned();
    set(env, "SSH_CONNECTION", &connection);
}

/// `antigravityUsageEnvironment`: `agy usage` ignores GEMINI_HOME and reads its sign-in under
/// `$HOME/.gemini`, so `home` points it at a copy of the instance's token.
pub(super) fn usage_env(base: &Env, home: Option<&Path>) -> Env {
    let mut env = without_removed(base);
    add_certificates(&mut env, base);
    if let Some(home) = home {
        set(&mut env, "HOME", &home.display().to_string());
        set(&mut env, "USERPROFILE", &home.display().to_string());
    }
    over_ssh(&mut env, base);
    set(&mut env, "AGY_ACP_FORCE_FILE_STORAGE", "1");
    set(&mut env, "AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    env
}

/// The profile once it is ready to run agy.
#[derive(Clone, Debug)]
pub(crate) struct Profile {
    pub directory: PathBuf,
    browser: String,
}

impl Profile {
    /// `prepareAntigravityProfile`.
    pub(crate) fn prepare(directory: &Path, auth: &Auth, user_home: &Path) -> Result<Self, String> {
        let helper = super::super::acp_flavor::self_command();
        // Python splits BROWSER on path separators before it parses quotes.
        if helper.contains([':', '\r', '\n', '\0']) || helper.contains("%s") {
            return Err(
                "The T3 runtime path cannot be used to suppress Antigravity browser launches."
                    .into(),
            );
        }
        let quoted = |part: &str| format!("'{}'", part.replace('\'', r#"'"'"'"#));
        let browser = [helper.as_str(), BROWSER_COMMAND, "%s"]
            .map(quoted)
            .join(" ");
        let acp = directory.join("antigravity-acp");
        for folder in [directory, acp.as_path()] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(folder)
                .map_err(|_| "The Antigravity profile directory could not be created.")?;
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700))
                .map_err(|_| "The Antigravity profile directory permissions could not be set.")?;
        }
        fs::write(acp.join("settings.json"), auth.settings())
            .map_err(|_| "The Antigravity profile settings could not be written.")?;
        link_user_config(directory, user_home);
        Ok(Self {
            directory: directory.to_owned(),
            browser,
        })
    }

    /// `antigravityEnvironment`: the whole environment agy runs with.
    pub(crate) fn env(&self, base: &Env, auth: &Auth) -> Env {
        let mut env = without_removed(base);
        // The GCP pair is in settings.json, as GOOGLE_API_KEY takes precedence here.
        match auth.method.as_str() {
            "gemini-api-key" if !auth.api_key.is_empty() => {
                set(&mut env, "GEMINI_API_KEY", &auth.api_key);
            }
            "agent-platform" if !auth.api_key.is_empty() => {
                set(&mut env, "GOOGLE_API_KEY", &auth.api_key);
            }
            _ => {}
        }
        add_certificates(&mut env, base);
        if auth.method == "oauth-personal" {
            over_ssh(&mut env, base);
        }
        for (name, value) in [
            ("GEMINI_HOME", self.directory.display().to_string().as_str()),
            ("AGY_ACP_FORCE_FILE_STORAGE", "1"),
            // agy's docs specify "true"; the interactive CLI keeps updating itself with "1".
            ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
            ("BROWSER", self.browser.as_str()),
            ("PYTHONUNBUFFERED", "1"),
            ("ELECTRON_RUN_AS_NODE", "1"),
        ] {
            set(&mut env, name, value);
        }
        env
    }

    /// `buildAntigravityAcpSpawnInput`'s arguments.
    pub(crate) fn args(&self, log_file: Option<&Path>) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "acp".into(),
            "--gemini-dir".into(),
            self.directory.display().to_string(),
            "--app-data-dir".into(),
            // The CLI joins this beneath gemini-dir.
            "antigravity-acp".into(),
        ];
        if let Some(log) = log_file {
            args.extend(["--log-file".into(), log.display().to_string()]);
        }
        args
    }
}

pub(crate) fn token_path(profile: &Path) -> PathBuf {
    profile.join("antigravity-acp").join("acp_token.json")
}

/// `antigravityUserSkillDirectories`, and the user's own rules and servers.
const USER_CONFIG: [(&[&str], bool); 6] = [
    (&["config", "skills"], true),
    (&["antigravity-cli", "skills"], true),
    (&["AGENTS.md"], false),
    (&["GEMINI.md"], false),
    (&["config", "skills.json"], false),
    (&["config", "mcp_config.json"], false),
];

/// `linkAntigravityUserConfig`: a private home isolates credentials and hooks, so the user's global
/// skills, rules and MCP servers are linked in from `~/.gemini`.
fn link_user_config(profile: &Path, user_home: &Path) {
    let gemini = user_home.join(".gemini");
    for (segments, _) in USER_CONFIG {
        let relative: PathBuf = segments.iter().collect();
        let (link, target) = (profile.join(&relative), gemini.join(&relative));
        if let Err(error) = link_one(&link, &target) {
            eprintln!(
                "antigravity: {} is not linked into the profile: {error}",
                target.display()
            );
        }
    }
}

fn link_one(link: &Path, target: &Path) -> io::Result<()> {
    let linked = fs::read_link(link).ok();
    if !target.exists() {
        // The harness makes these folders itself, which fails on a dangling link.
        return match linked {
            Some(_) => fs::remove_file(link),
            None => Ok(()),
        };
    }
    match linked {
        Some(ref old)
            if link
                .parent()
                .is_some_and(|parent| parent.join(old) == target) =>
        {
            return Ok(());
        }
        Some(_) => fs::remove_file(link)?,
        None => match fs::symlink_metadata(link) {
            Err(_) => {}
            // An empty folder or file is the harness's placeholder from a launch without the link.
            Ok(info) if info.is_file() && info.len() == 0 => fs::remove_file(link)?,
            Ok(_) => fs::remove_dir(link)?,
        },
    }
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    std::os::unix::fs::symlink(target, link)
}

/// `AntigravityAuthorizationUrl`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Authorization {
    pub url: String,
    pub redirect: String,
    pub state: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkKind {
    /// Google returns to a port agy listens on.
    Loopback,
    /// Google shows a code to paste back.
    Code,
}

/// `parseAntigravityAuthorizationUrl`: only Google's own sign-in link is ever shown.
pub(crate) fn authorization(text: &str, kind: LinkKind) -> Option<Authorization> {
    static LOOPBACK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^http://127\.0\.0\.1:([1-9][0-9]{0,4})/$").expect("regex"));
    if text.len() > MAX_URL || text.contains(char::is_whitespace) {
        return None;
    }
    let url = url::Url::parse(text).ok()?;
    let only = |name: &str| {
        let mut values = url.query_pairs().filter(|(key, _)| key == name);
        let value = values.next()?.1.into_owned();
        values.next().is_none().then_some(value)
    };
    let path = if kind == LinkKind::Loopback {
        "/o/oauth2/v2/auth"
    } else {
        "/o/oauth2/auth"
    };
    let (state, redirect) = (only("state")?, only("redirect_uri")?);
    let valid = url.origin().ascii_serialization() == "https://accounts.google.com"
        && url.path() == path
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none_or(str::is_empty)
        && only("response_type")? == "code"
        && (1..=512).contains(&state.len())
        && !state.contains(char::is_whitespace)
        && match kind {
            LinkKind::Code => redirect == CODE_REDIRECT,
            LinkKind::Loopback => LOOPBACK
                .captures(&redirect)
                .and_then(|port| port[1].parse::<u16>().ok())
                .is_some_and(|port| port >= 1_024),
        };
    valid.then(|| Authorization {
        url: text.to_owned(),
        redirect,
        state,
    })
}

/// `antigravityLoginResponse`: the code Google's page showed, or that page's address, which must
/// answer this sign-in.
pub(crate) fn login_response(pending: &Authorization, response: &str) -> Option<String> {
    static CODE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\w./~-]{1,2048}$").expect("regex"));
    let value = response.trim();
    if CODE.is_match(value) && value.is_ascii() {
        return Some(value.to_owned());
    }
    if value.len() > MAX_URL || value.contains(char::is_whitespace) {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    let only = |name: &str| {
        let mut values = url.query_pairs().filter(|(key, _)| key == name);
        let value = values.next()?.1.into_owned();
        values.next().is_none().then_some(value)
    };
    let page = format!("{}{}", url.origin().ascii_serialization(), url.path());
    (page == pending.redirect
        && url.username().is_empty()
        && url.password().is_none()
        && only("state")? == pending.state
        && !only("code")?.is_empty())
    .then(|| value.to_owned())
}

/// A sign-in link on one line of agy's output, as it prints it itself or through
/// [`BROWSER_COMMAND`].
pub(crate) fn printed_link(line: &str) -> Option<Authorization> {
    let line = line.trim_end_matches('\r');
    if let Some(url) = line.strip_prefix(STDOUT_PREFIX) {
        return authorization(url, LinkKind::Loopback);
    }
    let url: String = serde_json::from_str(line.strip_prefix(BROWSER_MARKER)?).ok()?;
    authorization(&url, LinkKind::Loopback)
}

/// What [`BROWSER_COMMAND`] prints for the link agy wanted opened.
pub(crate) fn browser_line(url: &str) -> String {
    format!("{BROWSER_MARKER}{}", json!(url))
}

/// `isAntigravitySignInRequiredError`. The 1.5 CLI answers `authenticate` with an internal error
/// when it has no sign-in and no display.
pub(crate) fn wants_sign_in(error: &super::super::acp::AcpError) -> bool {
    use super::super::acp::AcpError;
    match error {
        AcpError::Rpc { code: -32000, .. } | AcpError::SignInRequired => true,
        AcpError::Rpc {
            code: -32603,
            message,
            ..
        } => message.starts_with("No browser is available here"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_googles_own_link_is_shown_and_only_its_own_page_answers_it() {
        let link = |redirect: &str| {
            format!(
                "https://accounts.google.com/o/oauth2/auth?response_type=code&state=s1&redirect_uri={redirect}"
            )
        };
        let code = link("https%3A%2F%2Fantigravity.google%2Foauth-callback");
        let pending = authorization(&code, LinkKind::Code).expect("the link");
        assert!(authorization(&link("https%3A%2F%2Fevil.example%2F"), LinkKind::Code).is_none());
        assert!(authorization(&code, LinkKind::Loopback).is_none());
        assert!(authorization(&code.replace(".com", ".com.evil"), LinkKind::Code).is_none());
        assert_eq!(
            login_response(&pending, " 4/0Ab-c \n").as_deref(),
            Some("4/0Ab-c")
        );
        let page = "https://antigravity.google/oauth-callback?code=4%2F0&state=";
        assert!(login_response(&pending, &format!("{page}s1")).is_some());
        assert!(login_response(&pending, &format!("{page}s2")).is_none());
        assert!(login_response(&pending, "one\ntwo").is_none());
    }
}
