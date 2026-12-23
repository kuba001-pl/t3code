//! `t3 triage` (`cli/triage.ts`): writes the triage playbook and machine context, then hands the
//! terminal to an agent CLI that follows them.

use std::io::{IsTerminal as _, Write as _};
use std::path::Path;
use std::time::Duration;

use crate::config::ServerConfig;
use crate::host::triage::text::{Entry, build_launch_prompt};
use crate::host::triage::{Session, write_session};
use crate::workspace::editor::which;

use super::parser::Args;
use super::{Failure, Outcome, invocation, running_server};

struct Agent {
    id: &'static str,
    command: &'static str,
    label: &'static str,
    state_variable: &'static str,
    state_folder: &'static str,
    prompt_args: &'static [&'static str],
}

const AGENTS: [Agent; 3] = [
    Agent {
        id: "claude",
        command: "claude",
        label: "Claude Code",
        state_variable: "CLAUDE_CONFIG_DIR",
        state_folder: ".claude",
        prompt_args: &[],
    },
    Agent {
        id: "codex",
        command: "codex",
        label: "Codex",
        state_variable: "CODEX_HOME",
        state_folder: ".codex",
        prompt_args: &[],
    },
    Agent {
        id: "antigravity",
        command: "agy",
        label: "Antigravity",
        state_variable: "GEMINI_HOME",
        state_folder: ".gemini",
        prompt_args: &["--prompt-interactive"],
    },
];

impl Agent {
    fn state_dir(&self) -> String {
        std::env::var(self.state_variable)
            .ok()
            .map(|dir| dir.trim().to_owned())
            .filter(|dir| !dir.is_empty())
            .unwrap_or_else(|| {
                let home = Path::new(&crate::workspace::paths::home_dir()).join(self.state_folder);
                home.to_string_lossy().into_owned()
            })
    }
}

fn describe_server(state_dir: &Path) -> String {
    let Some(state) = running_server::runtime_state(state_dir) else {
        return "not running (no server-runtime.json; the server may never have started here)"
            .into();
    };
    let version = state["serverVersion"].as_str().map_or_else(
        || "version not recorded".to_owned(),
        |version| format!("version {version}"),
    );
    let (pid, origin) = (&state["pid"], state["origin"].as_str().unwrap_or_default());
    if running_server::live_runtime_state(state_dir).is_none() {
        return format!(
            "not running (state file is stale: pid {pid} is dead; last origin {origin}, {version})"
        );
    }
    format!("running (pid {pid}, {origin}, {version})")
}

/// `pickAgent`: asks until the answer names one; `None` once the input ends or is interrupted.
async fn pick(installed: &[&'static Agent]) -> Result<Option<&'static Agent>, Failure> {
    let menu: Vec<String> = installed
        .iter()
        .enumerate()
        .map(|(index, agent)| format!("  [{}] {}", index + 1, agent.label))
        .collect();
    let menu = menu.join("\n");
    loop {
        print!("Run triage with:\n{menu}\n> ");
        let _ = std::io::stdout().flush();
        let read = tokio::task::spawn_blocking(|| {
            let mut answer = String::new();
            let read = std::io::stdin().read_line(&mut answer);
            read.map(|count| (count > 0).then_some(answer))
        });
        let answer = tokio::select! {
            read = read => read
                .map_err(std::io::Error::other)
                .and_then(|read| read)
                .map_err(|error| Failure::error("PlatformError", error))?,
            _ = tokio::signal::ctrl_c() => None,
        };
        let Some(answer) = answer else {
            return Ok(None);
        };
        let answer = answer.trim();
        let by_number = answer
            .parse::<usize>()
            .ok()
            .filter(|number| number.to_string() == answer);
        let picked = by_number
            .and_then(|number| installed.get(number.checked_sub(1)?))
            .or_else(|| {
                installed
                    .iter()
                    .find(|agent| agent.id == answer.to_lowercase())
            });
        if let Some(agent) = picked {
            return Ok(Some(agent));
        }
    }
}

/// Runs the agent on this terminal and returns its exit code; an interrupted command takes the
/// agent with it.
async fn hand_over(command: &Path, args: &[String], cwd: &Path) -> Result<i32, Failure> {
    let mut child = tokio::process::Command::new(command)
        .args(args)
        .current_dir(cwd)
        .spawn()
        .map_err(|_| {
            Failure::error(
                "TriageAgentSpawnError",
                format!("Could not start `{}`.", command.display()),
            )
        })?;
    let waited = tokio::select! {
        status = child.wait() => Some(status),
        () = stopped() => None,
    };
    match waited {
        Some(status) => {
            let status = status.map_err(|error| Failure::error("PlatformError", error))?;
            Ok(status.code().unwrap_or(1))
        }
        None => {
            #[cfg(unix)]
            if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
                use nix::sys::signal::{Signal, kill};
                let _ = kill(nix::unistd::Pid::from_raw(pid), Signal::SIGTERM);
            }
            if tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
            Err(Failure::Exit(130))
        }
    }
}

async fn stopped() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn files(session: &Session) -> String {
    format!(
        "The triage prompt and machine context were written to:\n  {}\n  {}",
        session.prompt, session.context
    )
}

pub async fn run(args: &Args) -> Outcome {
    let base_dir = ServerConfig::base_dir_from(args.owned("base-dir"))?;
    // Triage is for the installed app: always its state, never a development server's.
    let config = ServerConfig::of_home(&base_dir)?;
    let entry = Entry::Cli {
        cli_version: crate::server_version().to_owned(),
        launched_as: invocation::cli_command("triage"),
    };
    let server = describe_server(&config.state_dir);
    let session = write_session(&config, &entry, &server, None)
        .await
        .map_err(|(error, path)| Failure::error("PlatformError", format!("{error} ({path})")))?;

    let installed: Vec<&'static Agent> = AGENTS
        .iter()
        .filter(|agent| which(agent.command).is_some())
        .collect();
    let agent = if let Some(requested) = args.text("agent") {
        let Some(agent) = installed.iter().find(|agent| agent.id == requested) else {
            let command = AGENTS
                .iter()
                .find(|agent| agent.id == requested)
                .map_or(requested, |agent| agent.command);
            return Err(Failure::error(
                "TriageAgentUnavailableError",
                format!("`{command}` is not installed or was not found on PATH."),
            ));
        };
        *agent
    } else {
        match installed[..] {
            [] => {
                println!(
                    "No supported agent CLI (claude, codex, agy) was found on this machine.\n\n{}\n\nPaste the prompt file into any coding agent to run triage by hand.",
                    files(&session)
                );
                return Ok(());
            }
            [only] => only,
            // The picker needs terminal output too, or its invisible prompt hangs.
            _ if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() => {
                return Err(Failure::error(
                    "TriageAgentChoiceRequiredError",
                    "Multiple supported agent CLIs are installed and there is no terminal to ask which to use. Re-run with --agent claude, --agent codex, or --agent antigravity.",
                ));
            }
            _ => {
                let Some(agent) = pick(&installed).await? else {
                    println!("\nNo agent started.");
                    return Ok(());
                };
                agent
            }
        }
    };

    let prompt = build_launch_prompt(&session.prompt);
    let mut agent_args: Vec<String> = Vec::new();
    if let Some(model) = args.owned("model") {
        agent_args.extend(["--model".into(), model]);
    }
    agent_args.extend(agent.prompt_args.iter().map(|&arg| arg.to_owned()));
    agent_args.push(prompt.clone());
    // The agent starts in the session's folder, so a relative PATH match is made absolute here.
    let command = which(agent.command).unwrap_or_else(|| agent.command.into());
    let command = std::path::absolute(&command).unwrap_or_else(|_| command.into());
    println!("Starting {}. It will ask what went wrong.\n", agent.label);
    let code = hand_over(&command, &agent_args, &session.directory).await?;
    if code == 0 {
        return Ok(());
    }
    let label = agent.label;
    println!(
        "\n{label} exited with code {code}.\n\n{label} keeps its state in {}.\nIf that drive is out of space, free some up or set {} to a folder on another drive.\n\n{}\n\nTo retry, start `{}` yourself with any flags it suggested, or use any coding agent, and give it this prompt:\n{prompt}",
        agent.state_dir(),
        agent.state_variable,
        files(&session),
        agent.command
    );
    Err(Failure::Exit(code))
}
