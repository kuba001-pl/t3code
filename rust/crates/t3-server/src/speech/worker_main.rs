//! The worker side of [`super::worker`]: `t3 __speech-worker <mode>`.

use std::fs::File;
use std::io::{self, Write as _};
use std::sync::Mutex;
use std::sync::mpsc;

use serde_json::{Value, json};

use super::worker::Message;

/// The pipe to the server. What a library prints on stdout goes nowhere instead.
pub(crate) struct Output(Mutex<File>);

impl Output {
    #[cfg(unix)]
    fn take() -> io::Result<Self> {
        let pipe = rustix::io::dup(rustix::stdio::stdout())?;
        rustix::stdio::dup2_stdout(File::options().write(true).open("/dev/null")?)?;
        Ok(Self(Mutex::new(pipe.into())))
    }

    #[cfg(windows)]
    fn take() -> io::Result<Self> {
        use std::os::windows::io::AsHandle as _;
        let pipe = io::stdout().as_handle().try_clone_to_owned()?;
        Ok(Self(Mutex::new(pipe.into())))
    }

    pub fn send(&self, message: &Message) {
        let sent = message
            .encode()
            .and_then(|frame| self.0.lock().expect("output").write_all(&frame));
        if sent.is_err() {
            end_at_once();
        }
    }

    fn reply(&self, answer: Result<Message, String>) {
        let mut message = answer.unwrap_or_else(|error| Message::new(json!({ "error": error })));
        if message.header.is_null() {
            message.header = json!({});
        }
        message.header["type"] = json!("reply");
        self.send(&message);
    }
}

/// Exit handlers of the libraries crash while inference is running, so none of them runs.
fn end_at_once() -> ! {
    #[cfg(unix)]
    let _ = rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    std::process::abort()
}

/// Reads requests on a thread of its own, so that the end of the input is noticed at once.
/// Messages without an answer go to `aside` instead.
fn requests(aside: impl Fn(&Value) -> bool + Send + 'static) -> mpsc::Receiver<Message> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        while let Ok(message) = Message::read(&mut input) {
            if !aside(&message.header) && sender.send(message).is_err() {
                break;
            }
        }
        end_at_once();
    });
    receiver
}

fn serve(
    output: &Output,
    aside: impl Fn(&Value) -> bool + Send + 'static,
    mut answer: impl FnMut(Message) -> Result<Message, String>,
) {
    for request in requests(aside) {
        output.reply(answer(request));
    }
}

pub(crate) fn run(args: &[String]) -> i32 {
    let [mode] = args else {
        eprintln!("t3: a speech worker needs a mode");
        return 2;
    };
    let output = match Output::take() {
        Ok(output) => output,
        Err(error) => {
            eprintln!("t3: a speech worker has no output: {error}");
            return 1;
        }
    };
    match mode.as_str() {
        "model" => {
            let mut recognizer = super::recognizer::Recognizer::default();
            serve(&output, |_| false, |request| recognizer.answer(request));
        }
        "cleanup" => {
            let mut engine = super::cleanup::Engine::default();
            serve(&output, |_| false, |request| engine.answer(&request.header));
        }
        "synthesis" => {
            let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = cancelled.clone();
            let aside = move |header: &Value| {
                let is_cancel = header["kind"] == super::synthesis_worker::CANCEL;
                if header["kind"] == "speak" || is_cancel {
                    stop.store(is_cancel, std::sync::atomic::Ordering::Relaxed);
                }
                is_cancel
            };
            let mut synthesizer = super::synthesis_worker::Synthesizer::default();
            serve(&output, aside, |request| {
                synthesizer.answer(&request, &cancelled, &|part| output.send(part))
            });
        }
        "math" => {
            use super::math::Reader;
            let read = move || {
                let mut reader = None;
                let answer = |request: Message| {
                    if reader.is_none() {
                        reader = Some(Reader::start()?);
                    }
                    let reader = reader.as_ref().expect("a started reader");
                    reader.answer(&request.header)
                };
                serve(&output, |_| false, answer);
            };
            let thread = std::thread::Builder::new().stack_size(Reader::STACK * 2);
            if let Err(error) = thread.spawn(read).map(std::thread::JoinHandle::join) {
                eprintln!("t3: a formula reader did not start: {error}");
                return 1;
            }
        }
        other => {
            eprintln!("t3: unknown speech worker mode {other}");
            return 2;
        }
    }
    0
}
