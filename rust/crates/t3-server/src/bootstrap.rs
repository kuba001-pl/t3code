//! What the desktop app hands the server it starts, on an inherited file descriptor
//! (`bootstrap.ts`, `packages/contracts/src/desktopBootstrap.ts`), and the credentials in it.
//! The descriptors it names for telemetry and the desktop browser are not used here. An app that
//! says `desktopAppUpdate` goes on listening on the same descriptor (`host/desktop_app.rs`).

use std::fmt::Write as _;
use std::io::Read;
use std::time::Duration;

use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;

use crate::scheduled_tasks::webhook::constant_time_equals;

const READ_TIMEOUT: Duration = Duration::from_secs(1);
const TOKEN_WINDOW_MS: i64 = 12 * 60 * 60 * 1000;
const TOKEN_TTL_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error("Failed to stat bootstrap file descriptor {0}.")]
    Stat(i64),
    #[error(
        "Failed to open bootstrap input stream for file descriptor {fd} via '{path}' on '{platform}'."
    )]
    Open {
        fd: i64,
        path: String,
        platform: &'static str,
    },
    #[error("Failed to read bootstrap envelope from file descriptor {0}.")]
    Read(i64),
    #[error("Failed to decode bootstrap envelope from file descriptor {0}.")]
    Decode(i64),
}

impl BootstrapError {
    pub fn tag(&self) -> &'static str {
        match self {
            Self::Stat(_) => "BootstrapFdStatError",
            Self::Open { .. } => "BootstrapInputStreamOpenError",
            Self::Read(_) => "BootstrapEnvelopeReadError",
            Self::Decode(_) => "BootstrapEnvelopeDecodeError",
        }
    }
}

#[derive(Deserialize)]
enum DesktopMode {
    #[serde(rename = "desktop")]
    Desktop,
}

/// `Schema.optional`: absent, but never null.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    #[expect(dead_code, reason = "only checked, as the envelope's one mode")]
    mode: DesktopMode,
    pub no_browser: bool,
    pub port: std::num::NonZeroU16,
    #[serde(default, deserialize_with = "present")]
    pub t3_home: Option<String>,
    pub host: String,
    desktop_bootstrap_token: String,
    #[serde(default, deserialize_with = "present")]
    desktop_bootstrap_secret: Option<String>,
    #[serde(default, deserialize_with = "present")]
    desktop_readiness_secret: Option<String>,
    #[serde(default)]
    desktop_app_update: bool,
    pub tailscale_serve_enabled: bool,
    pub tailscale_serve_port: std::num::NonZeroU16,
    #[serde(default, deserialize_with = "present")]
    pub otlp_traces_url: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub otlp_metrics_url: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub otlp_logs_url: Option<String>,
}

impl Bootstrap {
    pub fn launch(&self) -> DesktopLaunch {
        DesktopLaunch {
            token: self.desktop_bootstrap_token.clone(),
            secret: self.desktop_bootstrap_secret.clone(),
            readiness_secret: self.desktop_readiness_secret.clone(),
            takes_updates: self.desktop_app_update,
            started_at_ms: crate::time::now_ms(),
        }
    }
}

/// The credentials of the desktop app that started this server.
#[derive(Clone)]
pub struct DesktopLaunch {
    token: String,
    secret: Option<String>,
    readiness_secret: Option<String>,
    /// It answers requests for updates.
    pub takes_updates: bool,
    started_at_ms: i64,
}

impl std::fmt::Debug for DesktopLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DesktopLaunch")
    }
}

fn hmac_hex(secret: &str, message: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(message.as_bytes());
    let mut text = String::with_capacity(64);
    for byte in mac.finalize().into_bytes() {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

impl DesktopLaunch {
    /// Whether `credential` signs the desktop app in: a token of the current twelve hours or the
    /// ones beside them, or the launch's own token when the app sent no secret to derive from.
    pub fn accepts(&self, credential: &str, now_ms: i64) -> bool {
        match &self.secret {
            Some(secret) => {
                let window = now_ms.div_euclid(TOKEN_WINDOW_MS);
                (window - 1..=window + 1).any(|window| {
                    let token = hmac_hex(secret, &format!("t3-desktop-bootstrap:{window}"));
                    constant_time_equals(&token, credential)
                })
            }
            None => {
                !self.token.is_empty()
                    && now_ms < self.started_at_ms + TOKEN_TTL_MS
                    && constant_time_equals(&self.token, credential)
            }
        }
    }

    /// Tells the desktop app that this is the server it started, not another one on its port.
    pub fn readiness_proof(&self, challenge: &str) -> Option<String> {
        const LONGEST: usize = 128;
        let secret = self.readiness_secret.as_ref()?;
        (!challenge.is_empty() && challenge.encode_utf16().count() <= LONGEST)
            .then(|| hmac_hex(secret, &format!("t3-desktop-readiness:{challenge}")))
    }
}

/// `readBootstrapEnvelope`: the first line of `fd`, or `None` when it is closed, empty or silent.
pub fn read(fd: i64) -> Result<Option<Bootstrap>, BootstrapError> {
    let number = i32::try_from(fd)
        .ok()
        .filter(|fd| *fd >= 0)
        .ok_or(BootstrapError::Stat(fd))?;
    let Some(input) = open(number)? else {
        return Ok(None);
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(first_line(input)));
    match receiver.recv_timeout(READ_TIMEOUT) {
        Err(_) | Ok(Ok(None)) => Ok(None),
        Ok(Err(_)) => Err(BootstrapError::Read(fd)),
        Ok(Ok(Some(line))) => serde_json::from_slice(&line)
            .map(Some)
            .map_err(|_| BootstrapError::Decode(fd)),
    }
}

fn first_line(mut input: Box<dyn Read + Send>) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let size = input.read(&mut chunk)?;
        if let Some(end) = chunk[..size]
            .iter()
            .position(|b| matches!(b, b'\n' | b'\r'))
        {
            line.extend_from_slice(&chunk[..end]);
            return Ok(Some(line));
        }
        if size == 0 {
            return Ok((!line.is_empty()).then_some(line));
        }
        line.extend_from_slice(&chunk[..size]);
    }
}

#[cfg(unix)]
fn open(fd: i32) -> Result<Option<Box<dyn Read + Send>>, BootstrapError> {
    use std::io::ErrorKind;

    /// The descriptor itself, for one that cannot be opened again: a socket, or stdin under WSL.
    struct Inherited(i32);
    impl Read for Inherited {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            Ok(nix::unistd::read(self.0, buffer)?)
        }
    }

    let linux = cfg!(target_os = "linux");
    let path = format!("{}/{fd}", if linux { "/proc/self/fd" } else { "/dev/fd" });
    match std::fs::metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        // EBADF, from a closed `/dev/fd` entry.
        Err(error) if error.raw_os_error() == Some(nix::errno::Errno::EBADF as i32) => {
            return Ok(None);
        }
        Err(_) => return Err(BootstrapError::Stat(fd.into())),
        Ok(_) => {}
    }
    let duplicated = std::fs::File::open(&path);
    match duplicated {
        Ok(file) => Ok(Some(Box::new(file))),
        Err(error)
            if matches!(
                error.raw_os_error().map(nix::errno::Errno::from_raw),
                Some(
                    nix::errno::Errno::ENXIO
                        | nix::errno::Errno::EINVAL
                        | nix::errno::Errno::EPERM
                        | nix::errno::Errno::EACCES
                )
            ) =>
        {
            Ok(Some(Box::new(Inherited(fd))))
        }
        Err(_) => Err(BootstrapError::Open {
            fd: fd.into(),
            path,
            platform: if linux { "linux" } else { "darwin" },
        }),
    }
}

/// Only stdin can be read by number here, and that is what the desktop app uses.
#[cfg(not(unix))]
fn open(fd: i32) -> Result<Option<Box<dyn Read + Send>>, BootstrapError> {
    if fd == 0 {
        Ok(Some(Box::new(std::io::stdin())))
    } else {
        Err(BootstrapError::Read(fd.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(secret: Option<&str>) -> DesktopLaunch {
        DesktopLaunch {
            token: "launch-token".into(),
            secret: secret.map(str::to_owned),
            readiness_secret: Some("ready".into()),
            takes_updates: false,
            started_at_ms: 0,
        }
    }

    /// With a secret, the fixed token must not work: it would never expire for its holder.
    #[test]
    fn a_rotating_secret_replaces_the_launch_token() {
        let rotating = launch(Some("secret"));
        let token = |window: i64| hmac_hex("secret", &format!("t3-desktop-bootstrap:{window}"));
        let now = 10 * TOKEN_WINDOW_MS + 5;
        for (window, good) in [(8, false), (9, true), (10, true), (11, true), (12, false)] {
            assert_eq!(rotating.accepts(&token(window), now), good, "{window}");
        }
        assert!(!rotating.accepts("launch-token", 0));
        assert!(launch(None).accepts("launch-token", 0));
        assert!(!launch(None).accepts("launch-token", TOKEN_TTL_MS));
    }
}
