//! `t3 __ssh-helper` (`cli/sshHelper.ts`): what a desktop app asks of this machine over SSH while
//! it starts a server here.

use std::io::Write as _;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::parser::Args;
use super::service::manager::{compare_versions, is_exact_version};
use super::{Failure, Outcome, wait};

/// `DESKTOP_UPDATE_IN_PROGRESS_TTL_MS`.
const UPDATE_TTL_MS: f64 = 60_000.0;

fn print(text: &str) -> Outcome {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
    Ok(())
}

fn bad_port(name: &str, port: i64) -> Failure {
    Failure::error(
        "RangeError",
        format!("{name} should be >= 0 and < 65536. Received type number ({port})."),
    )
}

fn text<'a>(args: &'a Args, name: &str) -> &'a Path {
    Path::new(args.text(name).unwrap_or_default())
}

fn int(args: &Args, name: &str) -> i64 {
    args.int(name).unwrap_or(0)
}

/// `Number.parseInt`: the digits the text starts with.
fn leading_int(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let (sign, digits) = match text.strip_prefix('-') {
        Some(digits) => (-1, digits),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits.bytes().position(|byte| !byte.is_ascii_digit());
    let digits = &digits[..end.unwrap_or(digits.len())];
    Some(sign * digits.parse::<i64>().ok()?)
}

/// macOS permits a bind over a wildcard listener, so loopback connections are tried too.
fn is_free(port: u16) -> bool {
    use std::io::ErrorKind::TimedOut;
    let address = ([127, 0, 0, 1], port).into();
    TcpListener::bind(address).is_ok()
        && TcpStream::connect_timeout(&address, Duration::from_secs(1))
            .is_err_and(|error| error.kind() != TimedOut)
}

fn pick_port(args: &Args) -> Outcome {
    let saved = std::fs::read_to_string(text(args, "port-file")).unwrap_or_default();
    let start = leading_int(&saved).unwrap_or_else(|| int(args, "default-port"));
    for port in start..start.saturating_add(int(args, "scan-window")) {
        let checked = u16::try_from(port).map_err(|_| bad_port("options.port", port))?;
        if is_free(checked) {
            return print(&checked.to_string());
        }
    }
    Err(Failure::Exit(1))
}

enum Probe {
    Ready,
    Refused,
    NotReady,
}

async fn probe(http: &reqwest::Client, url: &str) -> Probe {
    let response = match http.get(url).send().await {
        Ok(response) => response,
        Err(error) => {
            let mut cause: Option<&dyn std::error::Error> = Some(&error);
            while let Some(error) = cause {
                let io = error.downcast_ref::<std::io::Error>();
                if io.is_some_and(|io| io.kind() == std::io::ErrorKind::ConnectionRefused) {
                    return Probe::Refused;
                }
                cause = error.source();
            }
            return Probe::NotReady;
        }
    };
    let status = response.status();
    match response.bytes().await {
        Ok(_) if status.is_success() => Probe::Ready,
        _ => Probe::NotReady,
    }
}

async fn wait_ready(args: &Args) -> Outcome {
    let port = int(args, "port");
    let port = u16::try_from(port).map_err(|_| bad_port("Port", port))?;
    let host = match args.text("host") {
        Some("::1") => "[::1]",
        _ => "127.0.0.1",
    };
    let url = format!("http://{host}:{port}/");
    let mut http = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::none());
    if let Ok(limit @ 1..) = u64::try_from(int(args, "probe-timeout-ms")) {
        let limit = Duration::from_millis(limit);
        http = http.connect_timeout(limit).read_timeout(limit);
    }
    let http = http
        .build()
        .map_err(|error| Failure::error("Error", error))?;
    let limit = u64::try_from(int(args, "timeout-ms")).unwrap_or(0);
    let started = Instant::now();
    let mut refused_only = true;
    while started.elapsed() < Duration::from_millis(limit) {
        match probe(&http, &url).await {
            Probe::Ready => return Ok(()),
            Probe::Refused => {}
            Probe::NotReady => refused_only = false,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // The desktop app reads 2 as "nothing listens on this port".
    Err(Failure::Exit(if refused_only { 2 } else { 1 }))
}

/// `Number(value)`, when that is a whole number.
fn js_integer(value: Option<&Value>) -> Option<i64> {
    let number = match value? {
        Value::Null => 0.0,
        Value::Bool(on) => f64::from(u8::from(*on)),
        Value::Number(number) => number.as_f64()?,
        Value::String(text) if text.trim().is_empty() => 0.0,
        Value::String(text) => text.trim().parse().ok()?,
        _ => return None,
    };
    (number.fract() == 0.0).then_some(number as i64)
}

/// `<pid> <port> <loopback host>` of the live server that wrote `runtime-file`.
fn runtime_port(args: &Args) -> Option<String> {
    let state = std::fs::read(text(args, "runtime-file")).ok()?;
    let state: Value = serde_json::from_slice(&state).ok()?;
    let pid = js_integer(state.get("pid"))?;
    let port = js_integer(state.get("port"))?;
    let origin = reqwest::Url::parse(state["origin"].as_str()?).ok()?;
    let host = match origin.host_str()? {
        "[::1]" => "::1",
        "127.0.0.1" | "localhost" => "127.0.0.1",
        _ => return None,
    };
    let process = rustix::process::Pid::from_raw(i32::try_from(pid).ok().filter(|pid| *pid > 0)?)?;
    let live = rustix::process::test_kill_process(process).is_ok();
    (live && origin.scheme() == "http").then(|| format!("{pid} {port} {host}"))
}

/// Whether `runtime-file` names `pid` and a server at or above this version.
fn keeps_server(args: &Args) -> bool {
    let state = std::fs::read(text(args, "runtime-file")).unwrap_or_default();
    let state: Value = serde_json::from_slice(&state).unwrap_or_default();
    let same = state["pid"].as_f64() == Some(int(args, "pid") as f64);
    let version = state["serverVersion"].as_str().unwrap_or_default();
    same && is_exact_version(version) && compare_versions(version, crate::server_version()).is_ge()
}

/// How long to wait for the server that replaces an updating one, in milliseconds.
fn update_remaining(marker: &Path) -> Option<f64> {
    let marker: Value = serde_json::from_slice(&std::fs::read(marker).ok()?).ok()?;
    let (started, expires) = (marker["startedAt"].as_f64()?, marker["expiresAt"].as_f64()?);
    let now = jiff::Timestamp::now().as_millisecond() as f64;
    let current = started <= now && expires > now;
    current.then(|| (expires - now).min(UPDATE_TTL_MS))
}

pub fn run(command: &str, args: &Args) -> Outcome {
    let exit = |well: bool| {
        if well { Ok(()) } else { Err(Failure::Exit(1)) }
    };
    match command {
        "pick-port" => pick_port(args),
        "wait-ready" => wait(wait_ready(args)),
        "runtime-port" => print(&runtime_port(args).ok_or(Failure::Exit(1))?),
        "update-remaining" => {
            let left = update_remaining(text(args, "marker-file"));
            print(&left.map(|left| left.to_string()).unwrap_or_default())
        }
        "keep-server" => exit(keeps_server(args)),
        _ => exit(crate::ownership::is_home_owned(text(args, "base-dir"))),
    }
}
