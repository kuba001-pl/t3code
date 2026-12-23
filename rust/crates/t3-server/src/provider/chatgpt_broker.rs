//! How a running managed Codex gets a fresh ChatGPT token (`CodexManagedTokenBroker.ts`): it runs
//! this binary as its token command, which asks the server over a private socket. The token is
//! never in Codex's arguments, environment or files.

use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OnceCell, Semaphore, watch};
use tokio::task::JoinHandle;

use super::chatgpt_auth::ChatGptAuth;
use super::lock;
use crate::config::ServerConfig;

const MAX_CONNECTIONS: usize = 32;
const MAX_JOBS: u32 = 16;
/// Stay below the 104 and 108 bytes macOS and Linux allow a socket's path.
const SOCKET_PATH_BYTES: usize = 100;
const REQUEST_BYTES: usize = 1024;
const RESPONSE_BYTES: usize = 64 * 1024;
const SOCKET_IDLE: Duration = Duration::from_secs(5);
/// The wait for the lock (40 s), the renewal (20 s) and some room.
pub(super) const COMMAND_TIMEOUT: Duration = Duration::from_secs(80);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    version: u8,
    instance_id: String,
    environment_id: String,
    profile_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    token: String,
}

impl Request {
    fn is_valid(&self) -> bool {
        let is_key = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        self.version == 1
            && !self.instance_id.is_empty()
            && !self.environment_id.is_empty()
            && self.profile_key.len() == 64
            && self.profile_key.bytes().all(is_key)
    }
}

/// The socket and its folder, which only this user can enter.
struct Listener {
    endpoint: PathBuf,
    folder: PathBuf,
    /// Tells the folder made here from one that took its place.
    identity: (u64, u64),
    jobs: Arc<Semaphore>,
    closing: watch::Sender<bool>,
    accepting: Mutex<Option<JoinHandle<()>>>,
}

pub(super) struct TokenBroker {
    config: ServerConfig,
    listener: OnceCell<Option<Arc<Listener>>>,
}

fn untrusted() -> std::io::Error {
    std::io::Error::other("Untrusted IPC folder")
}

fn make_folder(parent: &Path) -> std::io::Result<(PathBuf, (u64, u64))> {
    let parent = std::fs::canonicalize(parent)?;
    let folder = tempfile::Builder::new()
        .prefix("t3-token-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(&parent)?;
    let made = std::fs::symlink_metadata(folder.path())?;
    let around = std::fs::symlink_metadata(&parent)?;
    let closed = around.mode() & 0o022 == 0;
    let trusted = around.is_dir()
        && ((around.uid() == made.uid() && closed)
            || (around.uid() == 0 && (closed || around.mode() & 0o1000 != 0)));
    let private = made.is_dir() && made.mode() & 0o777 == 0o700;
    if !trusted || !private || folder.path().as_os_str().len() + "/s".len() > SOCKET_PATH_BYTES {
        return Err(untrusted());
    }
    Ok((folder.keep(), (made.dev(), made.ino())))
}

impl Listener {
    /// Never removes another process's files or a folder that took this one's place.
    fn remove(&self) {
        let ours = std::fs::symlink_metadata(&self.folder)
            .is_ok_and(|now| now.is_dir() && (now.dev(), now.ino()) == self.identity);
        if ours {
            let _ = std::fs::remove_file(&self.endpoint);
            let _ = std::fs::remove_dir(&self.folder);
        }
    }

    fn open(config: &ServerConfig) -> std::io::Result<Arc<Self>> {
        let environment = crate::environment::load_or_create_environment_id(&config.state_dir)?;
        let (folder, identity) =
            make_folder(&std::env::temp_dir()).or_else(|_| make_folder(Path::new("/tmp")))?;
        let listener = Arc::new(Self {
            endpoint: folder.join("s"),
            folder,
            identity,
            jobs: Arc::new(Semaphore::new(MAX_JOBS as usize)),
            closing: watch::Sender::default(),
            accepting: Mutex::default(),
        });
        let socket = UnixListener::bind(&listener.endpoint).and_then(|socket| {
            let private = std::fs::Permissions::from_mode(0o600);
            std::fs::set_permissions(&listener.endpoint, private).map(|()| socket)
        });
        let socket = socket.inspect_err(|_| listener.remove())?;
        let accepting = listener.clone().accept(socket, config.clone(), environment);
        *lock(&listener.accepting) = Some(tokio::spawn(accepting));
        Ok(listener)
    }

    async fn accept(self: Arc<Self>, socket: UnixListener, config: ServerConfig, own: String) {
        let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let mut closing = self.closing.subscribe();
        loop {
            let accepted = tokio::select! {
                accepted = socket.accept() => accepted,
                _ = closing.wait_for(|closing| *closing) => return,
            };
            let Ok((stream, _)) = accepted else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let Ok(connection) = connections.clone().try_acquire_owned() else {
                continue;
            };
            let (listener, config, own) = (self.clone(), config.clone(), own.clone());
            tokio::spawn(async move {
                listener.serve(stream, &config, &own).await;
                drop(connection);
            });
        }
    }

    async fn serve(&self, mut stream: UnixStream, config: &ServerConfig, own: &str) {
        let mut closing = self.closing.subscribe();
        let request = tokio::select! {
            request = tokio::time::timeout(SOCKET_IDLE, read_frame(&mut stream)) => request,
            _ = closing.wait_for(|closing| *closing) => return,
        };
        let request = request.ok().flatten();
        let request = request.and_then(|frame| serde_json::from_slice::<Request>(&frame).ok());
        let Some(request) = request.filter(|request| {
            request.is_valid() && request.environment_id == own && !*self.closing.borrow()
        }) else {
            return;
        };
        let Ok(_job) = self.jobs.clone().try_acquire_owned() else {
            return;
        };
        let Ok(auth) = ChatGptAuth::of_instance(config, &request.instance_id, None) else {
            return;
        };
        // A renewal that started is saved even when nobody waits for it any longer.
        let access = auth.access(Some(request.profile_key));
        let Ok(Ok(credentials)) = tokio::time::timeout(COMMAND_TIMEOUT, access).await else {
            return;
        };
        let answer = format!("{}\n", json!({"token": credentials.access_token}));
        if answer.len() <= RESPONSE_BYTES && !*self.closing.borrow() {
            let write = async {
                stream.write_all(answer.as_bytes()).await?;
                stream.shutdown().await
            };
            let _ = tokio::time::timeout(SOCKET_IDLE, write).await;
        }
    }
}

/// One line and nothing after it.
async fn read_frame(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut frame = Vec::new();
    let mut chunk = [0; REQUEST_BYTES];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .ok()
            .filter(|read| *read > 0)?;
        frame.extend_from_slice(&chunk[..read]);
        if frame.len() > REQUEST_BYTES {
            return None;
        }
        if let Some(end) = frame.iter().position(|byte| *byte == b'\n') {
            let is_last = end + 1 == frame.len();
            frame.truncate(end);
            return is_last.then_some(frame);
        }
    }
}

impl TokenBroker {
    pub fn new(config: ServerConfig) -> Self {
        Self {
            config,
            listener: OnceCell::new(),
        }
    }

    /// The socket, opened for the first Codex that needs it; `None` when it could not be.
    pub async fn endpoint(&self) -> Option<PathBuf> {
        let opened = self.listener.get_or_init(|| async {
            Listener::open(&self.config)
                .inspect_err(|error| eprintln!("provider: no managed token listener: {error}"))
                .ok()
        });
        opened
            .await
            .as_ref()
            .map(|listener| listener.endpoint.clone())
    }

    /// Lets renewals in progress finish and be saved.
    pub async fn shutdown(&self) {
        let Some(Some(listener)) = self.listener.get() else {
            return;
        };
        listener.closing.send_replace(true);
        let accepting = lock(&listener.accepting).take();
        if let Some(accepting) = accepting {
            let _ = accepting.await;
        }
        let _ = listener.jobs.acquire_many(MAX_JOBS).await;
        listener.remove();
    }
}

fn ask(args: &[String]) -> Option<String> {
    let [endpoint, instance_id, environment_id, profile_key] = args else {
        return None;
    };
    let request = Request {
        version: 1,
        instance_id: instance_id.clone(),
        environment_id: environment_id.clone(),
        profile_key: profile_key.clone(),
    };
    if !request.is_valid() {
        return None;
    }
    let end = Instant::now() + COMMAND_TIMEOUT;
    let mut stream = std::os::unix::net::UnixStream::connect(endpoint).ok()?;
    let mut line = serde_json::to_vec(&request).ok()?;
    line.push(b'\n');
    stream.write_all(&line).ok()?;
    let (mut frame, mut chunk) = (Vec::new(), [0; 4096]);
    loop {
        let left = end.checked_duration_since(Instant::now())?;
        stream.set_read_timeout(Some(left)).ok()?;
        let read = stream.read(&mut chunk).ok().filter(|read| *read > 0)?;
        frame.extend_from_slice(&chunk[..read]);
        if frame.len() > RESPONSE_BYTES {
            return None;
        }
        if let Some(end) = frame.iter().position(|byte| *byte == b'\n') {
            if end + 1 != frame.len() {
                return None;
            }
            let answer: Response = serde_json::from_slice(&frame[..end]).ok()?;
            return Some(answer.token).filter(|token| !token.is_empty());
        }
    }
}

/// `t3 __managed-chatgpt-token <endpoint> <instance> <environment> <profile>`: Codex takes the bare
/// token from stdout.
pub fn run_token_command(args: &[String]) -> Result<String, &'static str> {
    ask(args).ok_or("Could not access the managed ChatGPT connection. Reconnect in T3 Code.")
}
