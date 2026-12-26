//! One app per configuration folder, and the socket `t3 app` opens projects through
//! (`DesktopAppActivation.ts`). A second start asks the first, over the same socket, to come to
//! the front, and ends.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::{AnyWindowHandle, App, AsyncApp, Entity};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use crate::bridge;
use crate::local_server::Home;
use crate::session::{Selection, Session};

const MAX_REQUEST: usize = 64 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);
/// A cleaner of the temporary folder may have removed the socket.
const RECLAIM: Duration = Duration::from_secs(60);
const REVEAL: &str = "reveal";

/// Held while the app runs; the system lets go of it when the process ends, however it ends.
pub struct Instance {
    _lock: std::fs::File,
}

/// `None` when another app has this configuration, which has been asked to show itself.
pub fn claim() -> Option<Instance> {
    let dir = crate::credentials::config_dir()?;
    let opened = std::fs::create_dir_all(&dir).and_then(|()| {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("instance.lock"))
    });
    let lock = match opened {
        Ok(lock) => lock,
        Err(error) => {
            eprintln!(
                "could not open {}: {error}",
                dir.join("instance.lock").display()
            );
            return None;
        }
    };
    if lock.try_lock().is_ok() {
        return Some(Instance { _lock: lock });
    }
    if let Err(error) = ask_to_show() {
        eprintln!("T3 Code is already running, and did not answer: {error}");
    }
    None
}

fn ask_to_show() -> std::io::Result<()> {
    let address = address().ok_or_else(|| std::io::Error::other("no configuration folder"))?;
    let mut stream = std::os::unix::net::UnixStream::connect(address)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.write_all(format!("{}\n", json!({"version": 1, "type": REVEAL})).as_bytes())?;
    stream.read_exact(&mut [0])
}

/// `resolveDesktopAppControlAddress`, as `t3 app` computes it.
fn address() -> Option<PathBuf> {
    let state = match Home::own() {
        Some(home) => home.state,
        None => crate::credentials::config_dir()?,
    };
    let hash = Sha256::digest(state.to_string_lossy().as_bytes());
    let name: String = hash[..12]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let temp = ["TMPDIR", "TMP", "TEMP"].into_iter().find_map(|name| {
        let dir = std::env::var(name).ok().filter(|dir| !dir.is_empty())?;
        std::path::absolute(dir).ok()
    });
    let folder = format!("t3code-{}", nix::unistd::Uid::current());
    let file = format!("{name}.sock");
    let path = temp
        .unwrap_or_else(|| "/tmp".into())
        .join(&folder)
        .join(&file);
    let longest = if cfg!(target_os = "linux") { 107 } else { 103 };
    Some(if path.as_os_str().len() > longest {
        Path::new("/tmp").join(folder).join(file)
    } else {
        path
    })
}

/// The socket in a folder only this user can open, put in place whole.
fn bind(address: &Path) -> std::io::Result<UnixListener> {
    let folder = address.parent().unwrap_or(Path::new("/"));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    let found = std::fs::symlink_metadata(folder)?;
    if !found.is_dir() || found.uid() != nix::unistd::Uid::current().as_raw() {
        return Err(std::io::Error::other(format!(
            "{} is not a folder of this user",
            folder.display()
        )));
    }
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))?;
    let staged = folder.join(format!(
        "{}.tmp",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    ));
    let listener = UnixListener::bind(&staged)?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&staged, address)?;
    Ok(listener)
}

type Asked = (Value, oneshot::Sender<Value>);

async fn serve(address: PathBuf, asked: mpsc::UnboundedSender<Asked>) {
    loop {
        let listener = match bind(&address) {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("desktop app control socket unavailable: {error}");
                return;
            }
        };
        let own = std::fs::symlink_metadata(&address)
            .map(|found| found.ino())
            .ok();
        while let Ok(accepted) = {
            let mut waited = tokio::time::interval(RECLAIM);
            waited.tick().await;
            loop {
                tokio::select! {
                    accepted = listener.accept() => break accepted,
                    _ = waited.tick() => {
                        if std::fs::symlink_metadata(&address).is_err() {
                            break Err(std::io::Error::other("removed"));
                        }
                    }
                }
            }
        } {
            tokio::spawn(answer(accepted.0, asked.clone()));
        }
        // Another app that took the address over keeps it.
        let there = std::fs::symlink_metadata(&address)
            .map(|found| found.ino())
            .ok();
        if there.is_some() && there != own {
            return;
        }
        tokio::time::sleep(RECLAIM).await;
    }
}

fn failure(id: &str, code: &str, message: &str) -> Value {
    json!({"version": 1, "requestId": id, "ok": false, "code": code, "message": message})
}

async fn read_line(stream: &mut UnixStream) -> Option<Result<Vec<u8>, ()>> {
    let mut line = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let size = stream
            .read(&mut chunk)
            .await
            .ok()
            .filter(|size| *size > 0)?;
        line.extend_from_slice(&chunk[..size]);
        if line.len() > MAX_REQUEST {
            return Some(Err(()));
        }
        if let Some(end) = line.iter().position(|byte| *byte == b'\n') {
            line.truncate(end);
            return Some(Ok(line));
        }
    }
}

async fn answer(mut stream: UnixStream, asked: mpsc::UnboundedSender<Asked>) {
    let Ok(Some(line)) = tokio::time::timeout(READ_TIMEOUT, read_line(&mut stream)).await else {
        return;
    };
    let invalid = |id: &str, message: &str| failure(id, "invalid-request", message);
    let response = match line.map(|line| serde_json::from_slice::<Value>(&line)) {
        Err(()) => invalid("invalid-request", "The desktop app request is too large."),
        Ok(Err(_)) => invalid(
            "invalid-request",
            "The desktop app request is not valid JSON.",
        ),
        Ok(Ok(request)) => {
            let id = text(&request, "requestId")
                .unwrap_or("invalid-request")
                .to_owned();
            if !is_request(&request) {
                invalid(&id, "The desktop app request is invalid.")
            } else {
                let (reply, answered) = oneshot::channel();
                let _ = asked.send((request, reply));
                tokio::select! {
                    answer = tokio::time::timeout(REQUEST_TIMEOUT, answered) => match answer {
                        Ok(Ok(answer)) => answer,
                        Ok(Err(_)) => failure(&id, "renderer-unavailable", "T3 Code is shutting down."),
                        Err(_) => failure(
                            &id,
                            "request-timeout",
                            "The desktop app did not finish opening the project in time.",
                        ),
                    },
                    // The command closed: nobody waits for the project any more.
                    _ = stream.readable() => return,
                }
            }
        }
    };
    let _ = stream.write_all(format!("{response}\n").as_bytes()).await;
}

fn text<'a>(request: &'a Value, name: &str) -> Option<&'a str> {
    let text = request[name].as_str()?;
    (!text.is_empty() && text.trim() == text).then_some(text)
}

fn is_request(request: &Value) -> bool {
    request["version"] == 1
        && match request["type"].as_str() {
            Some(REVEAL) => true,
            Some("open-workspace") => {
                text(request, "requestId").is_some()
                    && text(request, "workspaceRoot").is_some()
                    && matches!(
                        request["platform"].as_str(),
                        Some("linux" | "darwin" | "win32")
                    )
            }
            _ => false,
        }
}

/// Answers `t3 app` and later starts of this app for as long as the app runs.
pub fn listen(window: AnyWindowHandle, session: Entity<Session>, cx: &mut App) {
    let Some(address) = address() else {
        return;
    };
    let (asked, mut requests) = mpsc::unbounded_channel::<Asked>();
    drop(bridge::spawn(serve(address.clone(), asked)));
    cx.on_app_quit(move |_| {
        let _ = std::fs::remove_file(&address);
        async {}
    })
    .detach();
    cx.spawn(async move |cx: &mut AsyncApp| {
        while let Some((request, reply)) = requests.recv().await {
            let _ = window.update(cx, |_, window, cx| {
                cx.activate(true);
                window.activate_window();
            });
            if request["type"] == REVEAL {
                let _ = reply.send(json!({"ok": true}));
                continue;
            }
            let answer = open(&request, &reply, &session, cx).await;
            let _ = reply.send(answer);
        }
    })
    .detach();
}

/// `handleDesktopAppActivationRequest`: the folder's project, made when there is none, with a new
/// thread open in it.
async fn open(
    request: &Value,
    reply: &oneshot::Sender<Value>,
    session: &Entity<Session>,
    cx: &mut AsyncApp,
) -> Value {
    let id = request["requestId"].as_str().unwrap_or_default();
    let own = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let platform = request["platform"].as_str().unwrap_or_default();
    if platform != own {
        return failure(
            id,
            "platform-mismatch",
            &format!(
                "The command path is for {platform}, but the desktop app's primary environment uses {own}. Cross-platform path mapping is not supported."
            ),
        );
    }
    let unavailable = "The desktop app's primary local environment is not connected.";
    let mut path = request["workspaceRoot"].as_str().unwrap_or_default();
    while path.len() > 1 && path.ends_with('/') {
        path = &path[..path.len() - 1];
    }
    let mut asked = false;
    while !reply.is_closed() {
        let opened = session.update(cx, |session, cx| {
            let machine = session.primary();
            if !machine.is_connected() || !session.shell.is_synchronized(machine.key) {
                return None;
            }
            let server = machine.key;
            let project = session.shell.projects.iter().find(|project| {
                project.server == server && project.workspace_root.trim_end_matches('/') == path
            });
            match project.map(|project| project.id.clone()) {
                Some(project) => {
                    // Adding it has already opened a draft there.
                    let open = matches!(&session.selection, Selection::Draft { project: open, .. } if asked && *open == project);
                    if !open {
                        session.start_draft(project.clone(), cx);
                    }
                    match &session.selection {
                        Selection::Draft { id, .. } => Some(Ok((project, id.clone()))),
                        _ => Some(Err(())),
                    }
                }
                None => {
                    if !asked {
                        asked = true;
                        session.add_project(server, path.to_owned(), cx);
                    }
                    None
                }
            }
        });
        match opened {
            Some(Ok((project, thread))) => {
                return json!({"version": 1, "requestId": id, "ok": true, "projectId": project, "threadId": thread});
            }
            Some(Err(())) => {
                return failure(
                    id,
                    "thread-open-failed",
                    "T3 Code could not open a new thread for the project.",
                );
            }
            None => cx.background_executor().timer(POLL).await,
        }
    }
    failure(id, "environment-unavailable", unavailable)
}
