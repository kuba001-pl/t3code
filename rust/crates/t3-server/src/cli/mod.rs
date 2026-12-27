//! The `t3` command line (`apps/server/src/bin.ts`, `cli/`). `commands.json` declares it; each
//! module below runs one group of commands and answers with Node's words and exit codes.

mod app;
mod app_command;
pub(crate) mod app_release;
mod auth;
mod connect;
mod connect_request;
mod doctor;
mod environment;
mod feedback;
mod home;
mod install;
pub mod invocation;
pub(crate) mod launcher;
mod output;
mod pair;
mod parser;
mod policy;
mod project;
mod prompt;
pub(crate) mod prune;
mod running_server;
mod serve;
pub(crate) mod service;
mod settings;
mod setup;
mod spec;
mod ssh_helper;
mod theme;
mod theme_publish;
mod thread;
mod thread_project;
mod thread_run;
mod tools;
mod trace;
mod triage;
mod uninstall;
mod up;
pub(crate) mod update;
mod update_progress;
pub mod values;
mod workflow;

use std::borrow::Cow;

use output::{CliError, Terminal};
use parser::Args;
use values::Value;

/// Why a command did not end well.
#[derive(Debug)]
pub enum Failure {
    /// Help, and the complaints that led to it when there are any.
    Help(Vec<CliError>),
    /// Something the user can put right, shown on its own.
    User(String),
    /// Any other error, logged by its name.
    Error {
        tag: Cow<'static, str>,
        message: String,
    },
    /// An outcome a script expects, as one line on stderr.
    Line { message: String, code: i32 },
    /// The command said what there was to say.
    Exit(i32),
}

impl Failure {
    pub fn error(tag: impl Into<Cow<'static, str>>, message: impl std::fmt::Display) -> Self {
        Self::Error {
            tag: tag.into(),
            message: message.to_string(),
        }
    }
}

impl Failure {
    /// What it says, for a message about something larger.
    fn shown(&self) -> String {
        match self {
            Self::User(message) | Self::Error { message, .. } | Self::Line { message, .. } => {
                message.clone()
            }
            Self::Help(_) | Self::Exit(_) => String::new(),
        }
    }
}

impl From<crate::config::ConfigError> for Failure {
    fn from(error: crate::config::ConfigError) -> Self {
        let tag = match &error {
            crate::config::ConfigError::Bootstrap(error) => error.tag(),
            _ => "ConfigError",
        };
        Self::error(tag, error)
    }
}

impl From<rusqlite::Error> for Failure {
    fn from(error: rusqlite::Error) -> Self {
        Self::error("SqlError", error)
    }
}

type Outcome = Result<(), Failure>;

/// Whether this build can link T3 Connect.
pub fn has_connect() -> bool {
    crate::cloud::public_config::configured()
}

pub(crate) fn log(level: &str, message: &str) -> String {
    let now = jiff::Zoned::now();
    format!("[{}] {level} (#1): {message}", now.strftime("%H:%M:%S%.3f"))
}

/// `Effect.logWarning`.
pub(crate) fn warn(message: &str) {
    println!("{}", log("WARN", message));
}

/// A supervisor tells these apart from a crash.
fn exit_code(tag: &str) -> i32 {
    match tag {
        "ServerAlreadyRunningError" | "BootServiceUpdatingError" => {
            crate::ownership::EXIT_CODE_STATE_DIR_OWNED
        }
        "ManagedPolicyFileError" => crate::host::managed_policy::EXIT_CODE,
        _ => 1,
    }
}

/// Runs the command line and returns the exit code.
pub fn run(args: &[String]) -> i32 {
    let args = crate::host::shell_environment::take_ready(args);
    let terminal = Terminal::detect();
    if let [only] = args
        && matches!(only.as_str(), "--version" | "-v")
    {
        println!("{}", output::version(terminal));
        return 0;
    }
    if let Some(code) = serve::run_worker(args) {
        return code;
    }
    let parsed = parser::parse(args);
    let path = parsed.path.clone();
    let failure = match dispatch(&parsed, terminal) {
        Ok(()) => return 0,
        Err(failure) => failure,
    };
    match failure {
        Failure::Help(errors) => {
            println!("{}", output::help(&path, terminal));
            if errors.is_empty() {
                return 0;
            }
            eprintln!("{}", output::errors(&errors, terminal));
        }
        Failure::User(message) => {
            eprintln!("{}", output::errors(&[CliError::user(message)], terminal));
        }
        Failure::Error { tag, message } => {
            eprintln!("{}", log("ERROR", &format!("{tag}: {message}")));
            return exit_code(&tag);
        }
        Failure::Line { message, code } => {
            eprintln!("{message}");
            return code;
        }
        Failure::Exit(code) => return code,
    }
    1
}

fn dispatch(parsed: &parser::Parsed, terminal: Terminal) -> Outcome {
    let help = |error: CliError| Failure::Help(vec![error]);
    if !parsed.global_errors.is_empty() {
        let errors = parsed.global_errors.iter().chain(&parsed.errors);
        return Err(Failure::Help(errors.cloned().collect()));
    }
    let mut log_level = None;
    for flag in spec::globals() {
        let Some(value) = parsed.global(flag) else {
            continue;
        };
        match &*flag.name {
            // Checked after the command's own values, as Node does.
            "log-level" => log_level = Some(value),
            name => {
                let value = value.map_err(help)?;
                match name {
                    "help" => return Err(Failure::Help(Vec::new())),
                    "version" => println!("{}", output::version(terminal)),
                    "completions" => {
                        if let Value::Text(shell) = value {
                            println!("{}", spec::completions(&shell));
                        }
                    }
                    _ => {
                        return Err(Failure::User(
                            "The wizard is not part of this build; use --help.".into(),
                        ));
                    }
                }
                return Ok(());
            }
        }
    }
    if !parsed.errors.is_empty() {
        return Err(Failure::Help(parsed.errors.clone()));
    }
    let command = parsed.command();
    let path = &parsed.names()[1..];
    if !command.subcommands.is_empty() && command.params.is_empty() {
        // A group of commands does nothing itself.
        return Err(Failure::Help(Vec::new()));
    }
    let args = parsed.values().map_err(help)?;
    if let Some(Err(error)) = log_level {
        return Err(help(error));
    }
    run_command(path, &args)
}

/// Runs `command` on a runtime of its own; commands do one thing at a time.
fn wait<T>(command: impl Future<Output = Result<T, Failure>>) -> Result<T, Failure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Failure::error("PlatformError", error))?;
    let result = runtime.block_on(command);
    // A blocking read of a terminal must not hold the exit back.
    runtime.shutdown_background();
    result
}

/// A command that is interrupted ends with 130, whichever signal it was. The servers and `triage`
/// clean up after themselves first.
fn exit_when_interrupted() {
    std::thread::spawn(|| {
        let interrupted = wait(async {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{SignalKind, signal};
                let failed = |error| Failure::error("PlatformError", error);
                let mut terminate = signal(SignalKind::terminate()).map_err(failed)?;
                tokio::select! {
                    _ = terminate.recv() => {}
                    done = tokio::signal::ctrl_c() => done.map_err(failed)?,
                }
            }
            #[cfg(not(unix))]
            tokio::signal::ctrl_c()
                .await
                .map_err(|error| Failure::error("PlatformError", error))?;
            Ok(())
        });
        if interrupted.is_ok() {
            std::process::exit(130);
        }
    });
}

fn run_command(path: &[&str], args: &Args) -> Outcome {
    if !matches!(path, [] | ["start" | "serve" | "triage"]) {
        exit_when_interrupted();
    }
    match path {
        [] => serve::default(args),
        ["start"] => serve::start(args),
        ["serve"] => serve::serve(args),
        ["pair"] => wait(pair::run(args)),
        ["auth", rest @ ..] => wait(auth::run(rest, args)),
        ["theme", command] => theme::run(command, args),
        ["workflow", rest @ ..] => wait(workflow::run(rest, args)),
        ["browser", "setup"] => wait(async {
            crate::host::server_browser::host_check::setup(args.owned("base-dir"))
                .await
                .map_err(|message| Failure::error("BrowserSetupStepError", message))
        }),
        ["doctor"] => doctor::run(args),
        ["trace", "summary"] => trace::summary(args),
        ["triage"] => wait(triage::run(args)),
        ["policy", command] => policy::run(command, args),
        ["feedback"] => wait(feedback::submit(args)),
        ["feedback", "list"] => feedback::list(args),
        ["up"] => wait(up::run(args)),
        ["update"] => wait(update::run(args)),
        ["status"] => setup::status(args),
        ["service", command] => service::run(command, args),
        ["install"] => install::run(),
        ["uninstall"] => uninstall::run(args),
        ["app"] => app::run(args),
        ["__ssh-helper", command] => ssh_helper::run(command, args),
        ["environment", command] => wait(environment::run(command, args)),
        ["thread", command] => wait(thread::run(command, args)),
        ["project", command] => wait(project::run(command, args)),
        ["connect", ..] if !has_connect() => Err(Failure::Help(vec![CliError::user(
            "T3 Connect commands are unavailable: this build is missing T3 Connect public configuration.",
        )])),
        ["connect", rest @ ..] => wait(connect::run(rest, args)),
        _ => Err(Failure::User(format!(
            "`t3 {}` is not part of this build.",
            path.join(" ")
        ))),
    }
}
