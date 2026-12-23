//! Server configuration: flags > `T3CODE_*` env > defaults, as in `apps/server/src/cli/config.ts`
//! and `apps/server/src/config.ts`. Only the knobs the current slices use are honoured.

use std::path::{Path, PathBuf};

use crate::observability::Observability;

pub const DEFAULT_PORT: u16 = 3773;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Web,
    Desktop,
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub mode: Mode,
    /// `None` = 0: pick 3773 if free, else any free port (web default).
    pub port: Option<u16>,
    /// `None` = loopback, like the TS server's unset host.
    pub host: Option<String>,
    pub base_dir: PathBuf,
    pub state_dir: PathBuf,
    pub dev_url: Option<String>,
    pub dev_allowed_origins: Vec<String>,
    pub cwd: PathBuf,
    pub observability: Observability,
}

#[derive(Debug, Default, Clone)]
pub struct ServeFlags {
    pub port: Option<String>,
    pub host: Option<String>,
    pub base_dir: Option<String>,
    pub dev_url: Option<String>,
    pub mode: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid port {0:?}")]
    Port(String),
    #[error("invalid mode {0:?} (expected web or desktop)")]
    Mode(String),
    #[error("invalid {0} {1:?}")]
    Variable(String, String),
    #[error("cannot determine the home directory; pass --base-dir")]
    NoHome,
}

fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env(name: &str) -> Option<String> {
    non_blank(std::env::var(name).ok())
}

impl ServerConfig {
    pub fn resolve(flags: ServeFlags) -> Result<Self, ConfigError> {
        let mode = match non_blank(flags.mode)
            .or_else(|| env("T3CODE_MODE"))
            .as_deref()
        {
            None | Some("web") => Mode::Web,
            Some("desktop") => Mode::Desktop,
            Some(other) => return Err(ConfigError::Mode(other.to_owned())),
        };
        let port = match non_blank(flags.port).or_else(|| env("T3CODE_PORT")) {
            Some(text) => Some(
                text.parse::<u16>()
                    .map_err(|_| ConfigError::Port(text.clone()))?,
            ),
            None if mode == Mode::Desktop => Some(DEFAULT_PORT),
            None => None,
        };
        let host = non_blank(flags.host)
            .or_else(|| env("T3CODE_HOST"))
            .map(|host| normalize_host(&host))
            .or_else(|| (mode == Mode::Desktop).then(|| "127.0.0.1".to_owned()));
        let explicit_base = non_blank(flags.base_dir).or_else(|| env("T3CODE_HOME"));
        let base_dir_is_explicit = explicit_base.is_some();
        let base_dir = match explicit_base {
            Some(dir) => absolute(&expand_home(&dir)?),
            None => home_dir().ok_or(ConfigError::NoHome)?.join(".t3"),
        };
        let dev_url = non_blank(flags.dev_url).or_else(|| env("VITE_DEV_SERVER_URL"));
        let state_dir = base_dir.join(if dev_url.is_some() && !base_dir_is_explicit {
            "dev"
        } else {
            "userdata"
        });
        let dev_allowed_origins = env("T3CODE_DEV_ALLOWED_ORIGINS")
            .map(|list| {
                list.split(',')
                    .map(str::trim)
                    .filter(|origin| !origin.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let cwd = std::env::current_dir().unwrap_or_else(|_| base_dir.clone());
        let observability =
            Observability::resolve(&state_dir.join("logs"), &state_dir.join("settings.json"))?;
        Ok(Self {
            mode,
            port,
            host,
            base_dir,
            state_dir,
            dev_url,
            dev_allowed_origins,
            cwd,
            observability,
        })
    }

    /// Config for CLI commands that only locate a home (`t3 pair`).
    pub fn base_dir_from(flag: Option<String>) -> Result<PathBuf, ConfigError> {
        match non_blank(flag).or_else(|| env("T3CODE_HOME")) {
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

fn format_host_for_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

fn normalize_host(host: &str) -> String {
    let lowered = host.trim().to_ascii_lowercase();
    if lowered == "localhost" {
        "127.0.0.1".to_owned()
    } else {
        lowered.trim_end_matches('.').to_owned()
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn expand_home(path: &str) -> Result<PathBuf, ConfigError> {
    if path == "~" {
        return home_dir().ok_or(ConfigError::NoHome);
    }
    match path.strip_prefix("~/") {
        Some(rest) => Ok(home_dir().ok_or(ConfigError::NoHome)?.join(rest)),
        None => Ok(PathBuf::from(path)),
    }
}

/// Node's `path.resolve`: absolute and lexically normalized (the cookie name hashes this string).
fn absolute(path: &Path) -> PathBuf {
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
