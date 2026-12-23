//! The app's side of a preview worker (`t3-preview`): one child process per open document, which
//! ends when the document closes, takes too long or crashes.

use std::io;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use t3_preview::protocol::{HEADER_BYTES, Reply, Request, frame_head, frame_lengths};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};

use crate::bridge;

/// The argument that makes this program a worker instead of the app.
pub const ARGUMENT: &str = "__preview";
/// `FILE_PREVIEW_TIMEOUT`: opening a file, then each later request.
pub const OPEN_TIME: Duration = Duration::from_secs(30);
pub const REQUEST_TIME: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopped {
    TooSlow,
    /// It crashed, ran out of memory or was closed.
    Ended,
}

pub type Answered = Result<(Reply, Vec<u8>), Stopped>;

struct Job {
    request: Request,
    bytes: Arc<[u8]>,
    limit: Duration,
    answer: oneshot::Sender<Answered>,
}

pub struct Worker {
    jobs: mpsc::UnboundedSender<Job>,
    _process: bridge::Pump,
}

impl Worker {
    pub fn start() -> Self {
        let (jobs, mut queue) = mpsc::unbounded_channel::<Job>();
        let process = bridge::spawn_task(async move {
            let mut process: Option<Process> = None;
            while let Some(job) = queue.recv().await {
                // Someone who stopped waiting (a page scrolled past) needs no answer.
                if job.answer.is_closed() {
                    continue;
                }
                if process.is_none() {
                    process = Process::start().ok();
                }
                let Some(running) = &mut process else {
                    let _ = job.answer.send(Err(Stopped::Ended));
                    continue;
                };
                let asked = running.ask(&job.request, &job.bytes);
                let answer = match tokio::time::timeout(job.limit, asked).await {
                    Ok(Ok(answer)) => Ok(answer),
                    Ok(Err(_)) => Err(Stopped::Ended),
                    Err(_) => Err(Stopped::TooSlow),
                };
                let stopped = answer.is_err();
                let _ = job.answer.send(answer);
                if stopped {
                    // Dropping the process kills it; a document it held is gone.
                    return;
                }
            }
        });
        Self {
            jobs,
            _process: process,
        }
    }

    /// Requests are answered in order.
    pub fn ask(
        &self,
        request: Request,
        bytes: Arc<[u8]>,
        limit: Duration,
    ) -> impl Future<Output = Answered> + use<> {
        let (answer, answered) = oneshot::channel();
        let job = Job {
            request,
            bytes,
            limit,
            answer,
        };
        let _ = self.jobs.send(job);
        async move { answered.await.unwrap_or(Err(Stopped::Ended)) }
    }
}

struct Process {
    _child: Child,
    input: ChildStdin,
    output: ChildStdout,
}

impl Process {
    fn start() -> io::Result<Self> {
        // An update can replace the program while it runs; this link still names the old one.
        #[cfg(target_os = "linux")]
        let program = "/proc/self/exe";
        #[cfg(not(target_os = "linux"))]
        let program = std::env::current_exe()?;
        let mut child = Command::new(program)
            .arg(ARGUMENT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let pipes = child.stdin.take().zip(child.stdout.take());
        let (input, output) = pipes.ok_or(io::ErrorKind::BrokenPipe)?;
        Ok(Self {
            _child: child,
            input,
            output,
        })
    }

    async fn ask(&mut self, request: &Request, bytes: &[u8]) -> io::Result<(Reply, Vec<u8>)> {
        self.input
            .write_all(&frame_head(request, bytes.len())?)
            .await?;
        self.input.write_all(bytes).await?;
        self.input.flush().await?;
        let mut header = [0; HEADER_BYTES];
        self.output.read_exact(&mut header).await?;
        let (message, length) = frame_lengths(header)?;
        let mut json = vec![0; message];
        self.output.read_exact(&mut json).await?;
        let mut bytes = vec![0; length];
        self.output.read_exact(&mut bytes).await?;
        Ok((serde_json::from_slice(&json)?, bytes))
    }
}
