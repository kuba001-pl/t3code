//! `t3 up` (`cli/up.ts`): asks which devices may connect, writes that to `service.env` and has the
//! background service take it on. This build cannot make a T3 Connect link or install the service,
//! so it offers the local network only and otherwise names the command to keep running.

use std::io::IsTerminal as _;

use crate::config::ServerConfig;
use crate::host::managed_policy;

use super::home::{self, Home};
use super::invocation::host_cli_hint;
use super::parser::Args;
use super::prompt::{Choice, SelectWords, confirm, multi_select};
use super::service::env_file::ServiceEnv;
use super::service::manager::{Host, Problem, Restarted, Service, compare_versions};
use super::service::{CANNOT_INSTALL, serves_other_home, service_of};
use super::setup::{self, Setup};
use super::{Failure, Outcome};

const LAN: &str = "T3CODE_LAN";

const WORDS: SelectWords = SelectWords {
    all: "Select all",
    none: "Clear all",
    invert: "Invert selection",
};

fn next_steps(setup: &Setup, lan: bool, base_dir: Option<&str>) -> String {
    let mut lines = Vec::new();
    if setup.connect == Some(true) {
        lines.push("On your other device, sign in to T3 Connect with the same account.".to_owned());
    }
    if lan {
        let pair = host_cli_hint("pair", base_dir, &[]);
        lines.push(format!("Run `{pair}`. Use the code on your other device."));
    }
    if lines.is_empty() {
        lines.push(if setup.service.installed {
            "Remote access is off. T3 Code still runs here in the background.".into()
        } else {
            let run = host_cli_hint("", base_dir, &[]);
            format!("Remote access is off. Run `{run}` to use T3 Code here.")
        });
    }
    lines.join("\n")
}

/// What to run instead of the service.
fn print_serve_command(reason: &str, lan: bool, base_dir: Option<&str>) {
    // Explicit either way, so a T3CODE_LAN in the shell cannot override the choice.
    let command = host_cli_hint("serve", base_dir, &[if lan { "--lan" } else { "--no-lan" }]);
    println!("{reason} Keep this command running:\n  {command}");
    if let Ok(host) = std::env::var("T3CODE_HOST") {
        eprintln!(
            "T3CODE_HOST={host} in this shell overrides that choice. Unset it before you run the command."
        );
    }
}

/// The local network choice, asked for unless a flag or `--yes` settles it; `None` when the
/// question was left.
fn choose_lan(
    args: &Args,
    before: &Setup,
    interactive: bool,
    base_dir: Option<&str>,
) -> Result<Option<bool>, Failure> {
    let flag = args.given_flag("lan");
    if flag.is_some() || args.given_flag("connect").is_some() {
        return Ok(Some(flag.unwrap_or(before.lan)));
    }
    if interactive {
        if before.service.installed {
            println!("Current setup\n{}\n", setup::format(before, base_dir));
        }
        let choice = Choice {
            title: "Local network".into(),
            description: Some("LAN and tailnet. Pairing code required."),
            selected: before.lan,
        };
        let picked = multi_select("Allow connections through:", &WORDS, vec![choice]);
        return Ok(picked.map(|picked| !picked.is_empty()));
    }
    if !args.flag("yes") && !before.service.installed {
        return Err(Failure::User(
            "No terminal. Choose access with --lan, or use --yes for the default. See `t3 up --help`."
                .into(),
        ));
    }
    Ok(Some(before.lan))
}

fn refuse_what_policy_forbids() -> Outcome {
    match managed_policy::current() {
        Some(policy) if !managed_policy::allows_remote_clients(&policy.document) => {
            Err(Failure::error(
                "ManagedPolicyRefusedError",
                managed_policy::refused(&policy.document, "remote clients", None),
            ))
        }
        _ => Ok(()),
    }
}

fn set_up(args: &Args, service: &Service, config: &ServerConfig) -> Outcome {
    let base_dir = args.text("base-dir");
    let write_lan = |value: Option<&str>| ServiceEnv::read(&config.base_dir)?.set(LAN, value);
    let before = setup::read(service, config)?;
    if let Some(other) = &before.service.other_base_dir {
        return Err(serves_other_home(other, config));
    }
    let connect = args.given_flag("connect");
    if connect.is_some_and(|on| on != before.connect.unwrap_or(false)) {
        return Err(Failure::User(
            "T3 Connect is unavailable in this build.".into(),
        ));
    }
    let interactive =
        !args.flag("yes") && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let Some(lan) = choose_lan(args, &before, interactive, base_dir)? else {
        println!("Nothing changed.");
        return Ok(());
    };
    if lan && !before.lan {
        refuse_what_policy_forbids()?;
    }
    let installed = before.service.installed;
    if !installed && !lan && before.connect != Some(true) {
        if before.lan {
            write_lan(Some("false"))?;
        }
        println!("{}", next_steps(&before, false, base_dir));
        return Ok(());
    }

    let version = before.service.installed_version.as_deref();
    let newer =
        version.is_some_and(|version| compare_versions(version, crate::server_version()).is_gt());
    // A stopped service needs a start even when nothing else changed.
    let stopped = before.service.problems.contains(&Problem::ServiceStopped);
    let restart = installed && (before.service.current || newer) && (lan != before.lan || stopped);
    let update = installed && !before.service.current && !newer && !stopped;
    if (restart || update) && interactive && !stopped {
        let question = if update {
            "Update and restart T3 Code? Running agent turns will stop."
        } else {
            "Apply changes and restart? Running agent turns will stop."
        };
        if confirm(question, true) != Some(true) {
            println!("Nothing changed.");
            return Ok(());
        }
    }

    let previous = ServiceEnv::read(&config.base_dir)?
        .get(LAN)
        .map(str::to_owned);
    // Also with no service manager: the file records the choice that `t3 status` shows.
    write_lan(Some(if lan { "true" } else { "false" }))?;
    if let Some(host) = &before.host {
        eprintln!(
            "T3CODE_HOST={host} in service.env overrides the network choice. Remove it to apply it."
        );
    }

    if !before.service.supported {
        print_serve_command("Background service unavailable.", lan, base_dir);
    } else {
        if let Some(version) = version.filter(|_| newer) {
            println!("Keeping installed service version t3@{version}.");
        }
        if update && !interactive {
            println!("Updating T3 Code. Running agent turns will stop.");
        }
        if !newer && !before.service.current {
            if installed {
                // The old service still runs on the old value.
                write_lan(previous.as_deref())?;
                let up = host_cli_hint("up", base_dir, &[]);
                println!("Service setup failed: {CANNOT_INSTALL} Fix that, then run `{up}` again.");
            } else {
                let reason = format!("Service setup failed: {CANNOT_INSTALL}");
                print_serve_command(&reason, lan, base_dir);
            }
        } else if restart {
            if !interactive && !stopped {
                println!("Restarting T3 Code. Running agent turns will stop.");
            }
            let outcome = service.restart().inspect_err(|_| {
                // The failed restart may have started it with the new value.
                if write_lan(previous.as_deref()).is_ok() {
                    let _ = service.restart();
                }
            })?;
            match outcome {
                Restarted::Restarted => {}
                Restarted::Queued => {
                    println!("Restart queued. This session will disconnect.");
                }
                Restarted::Skipped => println!(
                    "The installed service was not restarted. Run `t3 service status` to see why."
                ),
            }
        }
    }

    // From what took effect: a failed service step can undo a choice.
    let after = setup::read(service, config)?;
    println!(
        "\nThis machine\n{}\n\n{}",
        setup::format(&after, base_dir),
        next_steps(&after, after.lan, base_dir)
    );
    Ok(())
}

pub fn run(args: &Args) -> Outcome {
    let home = Home::open(home::config(args)?)?;
    let host = Host::this();
    set_up(args, &service_of(&home.config, &host), &home.config)
}
