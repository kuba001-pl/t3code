//! This computer's own server: `t3`, run beside the app as the Electron app runs its one, and
//! talked to over the same protocol as any other server.
//!
//! Two executables rather than one that starts itself: this one links the window libraries, which
//! a machine that only serves need not have, and each `t3` command would start in 7 ms and 17 MB
//! instead of 3 ms and 11 MB.

mod exposure;
mod home;
mod orphan;
mod shell;
mod supervisor;
mod windows;
mod wire;

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::{App, AsyncApp, Global};
use tokio::sync::{mpsc, watch};

use crate::bridge;
pub use exposure::{
    Endpoint, Exposure, NETWORK, TAILSCALE_HTTPS, has_network_address, read as exposure,
    select as select_endpoint,
};
pub use home::{Home, last_started_version};
pub use supervisor::{Access, StartFailure, Status};
use supervisor::{Command, Launch};
pub use wire::Wire;

/// `BACKEND_QUIT_STOP_TIMEOUT`, and a moment to hear of it.
const STOP_TIMEOUT: Duration = Duration::from_secs(8);

struct LocalServer {
    home: Home,
    status: watch::Receiver<Status>,
    commands: mpsc::UnboundedSender<Command>,
    /// Taken by the updater, which answers the server.
    wire: Option<Wire>,
}

impl Global for LocalServer {}

/// `t3` in the folder of this executable.
pub fn program() -> PathBuf {
    let own = std::env::current_exe().unwrap_or_default();
    own.with_file_name(format!("t3{}", std::env::consts::EXE_SUFFIX))
}

/// Starts the server unless the settings leave it off, or this run has no home of its own.
pub fn start(cx: &mut App) {
    let Some(home) = Home::own().filter(|home| home.settings().local_server) else {
        return;
    };
    let Some(config_dir) = crate::credentials::config_dir() else {
        return;
    };
    let port = std::env::var("T3CODE_PORT").ok();
    let (wire, line) = wire::new();
    let launch = Launch {
        program: program(),
        home: home.clone(),
        config_dir,
        version: crate::VERSION.into(),
        port: port.and_then(|port| port.trim().parse().ok()),
        line,
    };
    let (status, changes) = watch::channel(Status::Starting);
    let (commands, asked) = mpsc::unbounded_channel();
    drop(bridge::spawn(supervisor::run(launch, status, asked)));
    cx.set_global(LocalServer {
        home,
        status: changes.clone(),
        commands,
        wire: Some(wire),
    });
    windows::follow(changes, cx);
    // The closure itself runs to its end; what it returns would only get a moment.
    cx.on_app_quit(|cx| {
        stop(cx);
        async {}
    })
    .detach();
}

/// The state of the server and its changes; `None` when this app has none.
pub fn status(cx: &App) -> Option<watch::Receiver<Status>> {
    Some(cx.try_global::<LocalServer>()?.status.clone())
}

/// What this computer's server asks of the app, once.
pub fn take_wire(cx: &mut App) -> Option<Wire> {
    cx.has_global::<LocalServer>()
        .then(|| cx.global_mut::<LocalServer>().wire.take())?
}

fn send(command: Command, cx: &App) {
    if let Some(server) = cx.try_global::<LocalServer>() {
        let _ = server.commands.send(command);
    }
}

/// The server refused this app's token.
pub fn renew(cx: &App) {
    send(Command::Renew, cx);
}

pub fn home(cx: &App) -> Option<&Home> {
    Some(&cx.try_global::<LocalServer>()?.home)
}

/// The port of a server that is ready.
pub fn port(cx: &App) -> Option<u16> {
    match &*cx.try_global::<LocalServer>()?.status.borrow() {
        Status::Ready(access) => access.url.port_or_known_default(),
        _ => None,
    }
}

pub fn restart(cx: &App) {
    send(Command::Restart, cx);
}

fn stop(cx: &App) {
    let (done, stopped) = std::sync::mpsc::channel();
    send(Command::Stop(done), cx);
    let _ = stopped.recv_timeout(STOP_TIMEOUT);
}

/// SIGINT and SIGTERM quit as the menu does, so the server is stopped too.
pub fn quit_on_signals(cx: &mut App) {
    let told = bridge::spawn(async {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut interrupt), Ok(mut terminate)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        told.await;
        cx.update(|cx| cx.quit());
    })
    .detach();
}
