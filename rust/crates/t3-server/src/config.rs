//! Server configuration: flags > `T3CODE_*` env > defaults, as in `apps/server/src/cli/config.ts`
//! and `apps/server/src/config.ts`. Only the knobs the current slices use are honoured.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::bootstrap::{BootstrapError, DesktopLaunch};
use crate::observability::{DesktopUrls, Observability};

pub const DEFAULT_PORT: u16 = 3773;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Web,
    Desktop,
}

/// How the server announces itself once it is ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartupPresentation {
    /// `t3`: opens the browser.
    Browser,
    /// `t3 serve`: prints pairing details.
    #[default]
    Headless,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub mode: Mode,
    /// `None` = 0: pick 3773 if free, else any free port (web default).
    pub port: Option<u16>,
    /// `None` = loopback, like the TS server's unset host.
    pub host: Option<String>,
    /// Bound to every interface, answering private networks only (`--lan`).
    pub private_network_only: bool,
    pub base_dir: PathBuf,
    pub state_dir: PathBuf,
    pub dev_url: Option<String>,
    pub dev_allowed_origins: Vec<String>,
    pub cwd: PathBuf,
    pub observability: Arc<Observability>,
    pub startup: StartupPresentation,
    pub no_browser: bool,
    /// Whether startup opens a project for `cwd`.
    pub auto_bootstrap_project: bool,
    /// The tailnet HTTPS port to publish this server on.
    pub tailscale_serve_port: Option<u16>,
    /// The desktop app's credentials, when it started this server.
    pub desktop: Option<DesktopLaunch>,
    /// `logWebSocketEvents`: whether every answered HTTP request is logged.
    pub log_requests: bool,
}

/// The server flags as given; everything unset falls back to the environment.
#[derive(Debug, Default, Clone)]
pub struct ServeFlags {
    pub mode: Option<Mode>,
    pub port: Option<u16>,
    pub host: Option<String>,
    pub base_dir: Option<String>,
    pub cwd: Option<String>,
    pub dev_url: Option<String>,
    pub no_browser: Option<bool>,
    pub auto_bootstrap_project: Option<bool>,
    pub tailscale_serve: Option<bool>,
    pub tailscale_serve_port: Option<u16>,
    pub lan: Option<bool>,
    pub bootstrap_fd: Option<i64>,
    pub log_requests: Option<bool>,
    pub startup: StartupPresentation,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// An environment variable that does not hold what it should, in Effect's words.
    #[error("SchemaError({expected}\n  at [\"{name}\"])")]
    Variable { name: String, expected: String },
    #[error(transparent)]
    Bootstrap(#[from] BootstrapError),
    #[error("cannot determine the home directory; pass --base-dir")]
    NoHome,
}

fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// `Config.option(...)`: an empty variable is an unset one.
fn variable<T>(
    name: &str,
    read: impl FnOnce(&str) -> Result<T, String>,
) -> Result<Option<T>, ConfigError> {
    let Ok(text) = std::env::var(name) else {
        return Ok(None);
    };
    if text.is_empty() {
        return Ok(None);
    }
    read(&text)
        .map(Some)
        .map_err(|expected| ConfigError::Variable {
            name: name.to_owned(),
            expected,
        })
}

fn text_variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|text| !text.is_empty())
}

fn one_of<T: Copy>(choices: &[(&str, T)]) -> impl FnOnce(&str) -> Result<T, String> {
    let known: Vec<String> = choices
        .iter()
        .map(|(name, _)| format!("\"{name}\""))
        .collect();
    let choices: Vec<(String, T)> = choices
        .iter()
        .map(|(name, value)| ((*name).to_owned(), *value))
        .collect();
    move |text| {
        choices
            .iter()
            .find(|(name, _)| name == text)
            .map(|(_, value)| *value)
            .ok_or_else(|| format!("Expected {}", known.join(" | ")))
    }
}

pub(crate) fn boolean(text: &str) -> Result<bool, String> {
    const LITERALS: [(&str, bool); 10] = [
        ("true", true),
        ("yes", true),
        ("on", true),
        ("1", true),
        ("y", true),
        ("false", false),
        ("no", false),
        ("off", false),
        ("0", false),
        ("n", false),
    ];
    one_of(&LITERALS)(text)
}

fn port(text: &str) -> Result<u16, String> {
    let number = crate::cli::values::integer(text)?;
    u16::try_from(number)
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| "Expected a value between 1 and 65535".to_owned())
}

/// The log levels `T3CODE_LOG_LEVEL` names.
const LOG_LEVELS: [&str; 8] = [
    "All", "Fatal", "Error", "Warn", "Info", "Debug", "Trace", "None",
];

impl ServerConfig {
    pub fn resolve(flags: ServeFlags) -> Result<Self, ConfigError> {
        // This server's log has one level; the variable is still checked as Node checks it.
        let levels = LOG_LEVELS.map(|level| (level, ()));
        variable("T3CODE_LOG_LEVEL", one_of(&levels))?;
        let variable_mode = variable(
            "T3CODE_MODE",
            one_of(&[("web", Mode::Web), ("desktop", Mode::Desktop)]),
        )?;
        let variable_port = variable("T3CODE_PORT", port)?;
        let variable_dev_url = variable("VITE_DEV_SERVER_URL", |text| {
            url::Url::parse(text)
                .map(String::from)
                .map_err(|_| "Expected a valid URL string".to_owned())
        })?;
        let no_browser = variable("T3CODE_NO_BROWSER", boolean)?;
        let bootstrap_fd = variable("T3CODE_BOOTSTRAP_FD", |text| {
            crate::cli::values::integer(text).map_err(str::to_owned)
        })?;
        let auto_bootstrap = variable("T3CODE_AUTO_BOOTSTRAP_PROJECT_FROM_CWD", boolean)?;
        let log_requests = variable("T3CODE_LOG_WS_EVENTS", boolean)?;
        let tailscale = variable("T3CODE_TAILSCALE_SERVE", boolean)?;
        let tailscale_port = variable("T3CODE_TAILSCALE_SERVE_PORT", port)?;
        let lan = variable("T3CODE_LAN", boolean)?;

        let bootstrap = match flags.bootstrap_fd.or(bootstrap_fd) {
            Some(fd) => crate::bootstrap::read(fd)?,
            None => None,
        };
        let bootstrap = bootstrap.as_ref();

        let mode = flags
            .mode
            .or(variable_mode)
            .or(bootstrap.map(|_| Mode::Desktop))
            .unwrap_or(Mode::Web);
        let dev_url = flags.dev_url.or(variable_dev_url);
        let explicit_base = non_blank(flags.base_dir.or_else(|| text_variable("T3CODE_HOME")));
        let base_dir_is_explicit = explicit_base.is_some();
        let given_base =
            explicit_base.or_else(|| non_blank(bootstrap.and_then(|b| b.t3_home.clone())));
        let base_dir = match given_base {
            Some(dir) => absolute(&expand_home(&dir)?),
            None => home_dir().ok_or(ConfigError::NoHome)?.join(".t3"),
        };
        let state_dir = base_dir.join(if dev_url.is_some() && !base_dir_is_explicit {
            "dev"
        } else {
            "userdata"
        });
        let cwd = match &flags.cwd {
            Some(cwd) => absolute(&expand_home(&normalize_cwd_argument(cwd))?),
            None => std::env::current_dir().unwrap_or_else(|_| base_dir.clone()),
        };
        let headless = flags.startup == StartupPresentation::Headless;
        let host = flags
            .host
            .or_else(|| text_variable("T3CODE_HOST"))
            .or_else(|| bootstrap.map(|b| b.host.clone()))
            .map(|host| normalize_host(&host));
        let private_network_only =
            host.is_none() && mode == Mode::Web && flags.lan.or(lan).unwrap_or(false);
        let host = host.or_else(|| {
            if private_network_only {
                Some("0.0.0.0".to_owned())
            } else {
                (mode == Mode::Desktop).then(|| "127.0.0.1".to_owned())
            }
        });
        let port = flags
            .port
            .or(variable_port)
            .or(bootstrap.map(|b| b.port.get()))
            .or_else(|| (mode == Mode::Desktop).then_some(DEFAULT_PORT));
        let dev_allowed_origins = text_variable("T3CODE_DEV_ALLOWED_ORIGINS")
            .map(|list| {
                list.split(',')
                    .map(str::trim)
                    .filter(|origin| !origin.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let urls = bootstrap.map_or_else(DesktopUrls::default, |b| DesktopUrls {
            traces: b.otlp_traces_url.clone(),
            metrics: b.otlp_metrics_url.clone(),
            logs: b.otlp_logs_url.clone(),
        });
        let log_requests = flags
            .log_requests
            .or(log_requests)
            .unwrap_or(dev_url.is_some());
        let observability = Observability::resolve(
            &state_dir.join("logs"),
            &state_dir.join("settings.json"),
            urls,
        )?;
        Ok(Self {
            mode,
            port,
            host,
            private_network_only,
            base_dir,
            state_dir,
            dev_url,
            dev_allowed_origins,
            cwd,
            observability: observability.into(),
            startup: flags.startup,
            no_browser: headless
                || flags
                    .no_browser
                    .or(no_browser)
                    .or(bootstrap.map(|b| b.no_browser))
                    .unwrap_or(mode == Mode::Desktop),
            auto_bootstrap_project: !headless
                && flags
                    .auto_bootstrap_project
                    .or(auto_bootstrap)
                    .unwrap_or(mode == Mode::Web),
            tailscale_serve_port: flags
                .tailscale_serve
                .or(tailscale)
                .or(bootstrap.map(|b| b.tailscale_serve_enabled))
                .unwrap_or(false)
                .then(|| {
                    flags
                        .tailscale_serve_port
                        .or(tailscale_port)
                        .or(bootstrap.map(|b| b.tailscale_serve_port.get()))
                        .unwrap_or(443)
                }),
            desktop: bootstrap.map(crate::bootstrap::Bootstrap::launch),
            log_requests,
        })
    }

    /// `ensureServerDirectories`: every folder a server or a command writes into.
    pub fn prepare_directories(&self) -> std::io::Result<()> {
        for dir in [
            self.cwd.clone(),
            self.state_dir.clone(),
            self.logs_dir().join("provider"),
            self.logs_dir().join("terminals"),
            self.attachments_dir(),
            self.base_dir.join("worktrees"),
            self.caches_dir(),
        ] {
            std::fs::create_dir_all(&dir)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.state_dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    /// The config of an installed app's home that nobody serves from here, for its paths.
    pub fn of_home(base_dir: &Path) -> Result<Self, ConfigError> {
        let state_dir = base_dir.join("userdata");
        let observability = Observability::resolve(
            &state_dir.join("logs"),
            &state_dir.join("settings.json"),
            DesktopUrls::default(),
        )?;
        Ok(Self {
            mode: Mode::Web,
            port: None,
            host: None,
            private_network_only: false,
            base_dir: base_dir.to_path_buf(),
            state_dir,
            dev_url: None,
            dev_allowed_origins: Vec::new(),
            cwd: base_dir.to_path_buf(),
            observability: observability.into(),
            startup: StartupPresentation::Headless,
            no_browser: true,
            auto_bootstrap_project: false,
            tailscale_serve_port: None,
            desktop: None,
            log_requests: false,
        })
    }

    #[cfg(test)]
    pub fn for_tests(base_dir: &Path) -> Self {
        Self::of_home(base_dir).expect("config of a test home")
    }

    /// Config for CLI commands that only locate a home (`t3 pair`).
    pub fn base_dir_from(flag: Option<String>) -> Result<PathBuf, ConfigError> {
        match non_blank(flag.or_else(|| text_variable("T3CODE_HOME"))) {
            Some(dir) => Ok(absolute(&expand_home(&dir)?)),
            None => Ok(home_dir().ok_or(ConfigError::NoHome)?.join(".t3")),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.state_dir.join("statev2.sqlite")
    }
    pub fn secrets_dir(&self) -> PathBuf {
        self.state_dir.join("secrets")
    }
    pub fn settings_path(&self) -> PathBuf {
        self.state_dir.join("settings.json")
    }
    pub fn keybindings_path(&self) -> PathBuf {
        self.state_dir.join("keybindings.json")
    }
    pub fn attachments_dir(&self) -> PathBuf {
        self.state_dir.join("attachments")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }
    pub fn caches_dir(&self) -> PathBuf {
        self.base_dir.join("caches")
    }

    /// Loopback means: host unset, `localhost`, `127.*` or `::1` (`auth/utils.ts:66-76`).
    pub fn is_loopback(&self) -> bool {
        self.host.as_deref().is_none_or(is_loopback_host)
    }

    pub fn is_dev(&self) -> bool {
        self.dev_url.is_some()
    }

    /// Host the listener binds to.
    pub fn bind_host(&self) -> String {
        match self.host.as_deref() {
            None => "127.0.0.1".to_owned(),
            Some("::" | "[::]") => "::".to_owned(),
            Some(host) => host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
        }
    }

    /// `http://<host>:<port>` as recorded in server-runtime.json and printed at startup.
    pub fn origin(&self, port: u16) -> String {
        let host = match self.host.as_deref() {
            Some(host) if !is_wildcard_host(host) => format_host_for_url(host),
            _ => "127.0.0.1".to_owned(),
        };
        format!("http://{host}:{port}")
    }
}

/// `isLoopbackHost`: `localhost` or a loopback IP literal. A name like `127.example.com` is not.
pub fn is_loopback_host(host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

pub fn is_wildcard_host(host: &str) -> bool {
    matches!(host, "0.0.0.0" | "::" | "[::]")
}

pub(crate) fn format_host_for_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// `localhost` binds the IPv4 loopback address; a wildcard loses its brackets.
fn normalize_host(host: &str) -> String {
    let plain = crate::host_address::normalize_hostname(host);
    if is_wildcard_host(&plain) {
        plain
    } else if plain == "localhost" {
        "127.0.0.1".to_owned()
    } else {
        host.to_owned()
    }
}

/// `normalizeServerCwdArgument`: spaces around a path are a paste's, unless the folder is
/// relative and may really start with them.
pub fn normalize_cwd_argument(argument: &str) -> String {
    let cwd = argument.trim_end();
    let trimmed = cwd.trim_start();
    let rooted = trimmed.starts_with('/') || trimmed == "~" || trimmed.starts_with("~/");
    if cwd == trimmed || matches!(trimmed, "." | "..") || rooted {
        trimmed.to_owned()
    } else {
        cwd.to_owned()
    }
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub(crate) fn expand_home(path: &str) -> Result<PathBuf, ConfigError> {
    if path == "~" {
        return home_dir().ok_or(ConfigError::NoHome);
    }
    match path.strip_prefix("~/") {
        Some(rest) => Ok(home_dir().ok_or(ConfigError::NoHome)?.join(rest)),
        None => Ok(PathBuf::from(path)),
    }
}

/// Node's `path.resolve`: absolute and lexically normalized (the cookie name hashes this string).
pub(crate) fn absolute(path: &Path) -> PathBuf {
    use std::path::Component;
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized
}
