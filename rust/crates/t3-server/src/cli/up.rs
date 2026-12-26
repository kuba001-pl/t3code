//! `t3 up` (`cli/up.ts`): asks which devices may connect, links or unlinks T3 Connect, writes the
//! local network's part to `service.env` and has the background service take it on. Where that
//! cannot be installed it names the command to keep running.

use std::io::IsTerminal as _;

use crate::cloud::config::{self, LinkMode};
use crate::host::managed_policy;

use super::connect::{Cloud, Install};
use super::invocation::host_cli_hint;
use super::parser::Args;
use super::prompt::{Choice, SelectWords, confirm, multi_select};
use super::service::env_file::ServiceEnv;
use super::service::manager::{
    Host, InstallOptions, Installed, Problem, Restarted, compare_versions,
};
use super::service::{reconcile, serves_other_home, service_of};
use super::setup::{self, Setup};
use super::{Failure, Outcome};

const LAN: &str = "T3CODE_LAN";

/// How the caller wants this machine reached; `None` keeps the route as it is, or asks.
pub(super) struct Access {
    pub connect: Option<bool>,
    pub lan: Option<bool>,
    pub yes: bool,
    pub headless: bool,
}

#[derive(Clone, Copy)]
struct Routes {
    connect: bool,
    lan: bool,
}

const WORDS: SelectWords = SelectWords {
    all: "Select all",
    none: "Clear all",
    invert: "Invert selection",
};

fn next_steps(routes: Routes, installed: bool, base_dir: Option<&str>) -> String {
    let mut lines = Vec::new();
    if routes.connect {
        lines.push("On your other device, sign in to T3 Connect with the same account.".to_owned());
    }
    if routes.lan {
        let pair = host_cli_hint("pair", base_dir, &[]);
        lines.push(format!("Run `{pair}`. Use the code on your other device."));
    }
    if lines.is_empty() {
        lines.push(if installed {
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

/// `planRoutes`, asked about unless a flag or `--yes` settles it; `None` when the question was
/// left. Any route flag means that nothing is asked and the other route stays as it is.
fn choose_routes(
    access: &Access,
    before: &Setup,
    interactive: bool,
    base_dir: Option<&str>,
) -> Result<Option<Routes>, Failure> {
    let on = before.connect == Some(true);
    if access.lan.is_some() || access.connect.is_some() {
        return Ok(Some(Routes {
            connect: access.connect.unwrap_or(on),
            lan: access.lan.unwrap_or(before.lan),
        }));
    }
    let start = Routes {
        // A new machine starts from T3 Connect.
        connect: on || (!before.service.installed && before.connect.is_some()),
        lan: before.lan,
    };
    if interactive {
        if before.service.installed {
            println!("Current setup\n{}\n", setup::format(before, base_dir));
        }
        let connect = before.connect.map(|_| Choice {
            title: "T3 Connect".into(),
            description: Some("Creates a tunnel to control your PC."),
            selected: start.connect,
        });
        let offers_connect = connect.is_some();
        let lan = Choice {
            title: "Local network".into(),
            description: Some("LAN and tailnet. Pairing code required."),
            selected: start.lan,
        };
        let choices = connect.into_iter().chain([lan]).collect();
        let picked = multi_select("Allow connections through:", &WORDS, choices);
        return Ok(picked.map(|picked| Routes {
            connect: offers_connect && picked.contains(&0),
            lan: picked.contains(&usize::from(offers_connect)),
        }));
    }
    if !access.yes && !before.service.installed {
        let flags = if before.connect.is_some() {
            "--connect or --lan"
        } else {
            "--lan"
        };
        return Err(Failure::User(format!(
            "No terminal. Choose access with {flags}, or use --yes for the default. See `t3 up --help`."
        )));
    }
    Ok(Some(start))
}

fn refuse_remote_clients() -> Outcome {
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

/// What a failed service step has to put back, so that the choices match what still runs.
struct Undo<'a> {
    cloud: &'a Cloud,
    lan: Option<String>,
    /// A link this run asked for, and whether one that only publishes was there before.
    linked: bool,
    published_only: bool,
}

impl Undo<'_> {
    /// The sign-in stays. With the link goes any tunnel the failed start stored, so that another
    /// run sees a change and restarts.
    async fn run(&self) -> Outcome {
        ServiceEnv::read(&self.cloud.home.config.base_dir)?.set(LAN, self.lan.as_deref())?;
        if !self.linked {
            return Ok(());
        }
        if self.published_only {
            let secrets = &self.cloud.connect.secrets;
            return config::set_desired_link(secrets, Some(LinkMode::PublishOnly))
                .map_err(|error| Failure::error("SecretStoreError", error));
        }
        self.cloud.disconnect(false).await.map(drop)
    }
}

pub(super) async fn set_up(args: &Args, access: &Access) -> Outcome {
    let cloud = Cloud::open(args)?;
    let home = &cloud.home.config;
    let host = Host::this();
    let service = service_of(home, &host);
    let base_dir = args.text("base-dir");
    let write_lan = |value: Option<&str>| ServiceEnv::read(&home.base_dir)?.set(LAN, value);
    let before = setup::read(&service, home)?;
    // Before any question or change.
    if let Some(other) = &before.service.other_base_dir {
        return Err(serves_other_home(other, &home.base_dir));
    }
    if before.connect.is_none() && access.connect == Some(true) {
        return Err(Failure::User(
            "T3 Connect is unavailable in this build.".into(),
        ));
    }
    let on = before.connect == Some(true);
    let published_only = before.connect.is_some()
        && config::desired_link(&cloud.connect.secrets)
            .map_err(|error| Failure::error("SecretStoreError", error))?
            == Some(LinkMode::PublishOnly);
    let interactive =
        !access.yes && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let Some(routes) = choose_routes(access, &before, interactive, base_dir)? else {
        println!("Nothing changed.");
        return Ok(());
    };
    if routes.connect && !on {
        cloud.require_allowed()?;
    }
    if routes.lan && !before.lan {
        refuse_remote_clients()?;
    }
    let installed = before.service.installed;
    // Nothing to run in the background, but a route left on is still turned off.
    if !installed && !routes.connect && !routes.lan {
        if on || before.connect_revoked {
            cloud.disconnect(false).await?;
        }
        if before.lan {
            write_lan(Some("false"))?;
        }
        println!("{}", next_steps(routes, false, base_dir));
        return Ok(());
    }

    let version = before.service.installed_version.as_deref();
    let newer =
        version.is_some_and(|version| compare_versions(version, crate::server_version()).is_gt());
    // A stopped service needs a start even when nothing else changed.
    let stopped = before.service.problems.contains(&Problem::ServiceStopped);
    // The service reads both routes only when it starts.
    let changes = routes.lan != before.lan || (routes.connect && !on);
    let restart = installed && (before.service.current || newer) && (changes || stopped);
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

    if routes.connect && !on {
        let linked = cloud
            .link(access.headless, LinkMode::Managed, Install::Quietly)
            .await?;
        let Some(identity) = linked else {
            return Ok(());
        };
        let identity = identity
            .filter(|identity| !identity.is_empty())
            .map_or_else(String::new, |identity| format!(" as {identity}"));
        println!("✓ Signed in to T3 Connect{identity}");
    }
    // A running server unlinks at once; when that fails, only a restart stops its tunnel.
    let unlink_failed =
        !routes.connect && (on || before.connect_revoked) && cloud.disconnect(false).await?;
    let undo = Undo {
        cloud: &cloud,
        lan: ServiceEnv::read(&home.base_dir)?
            .get(LAN)
            .map(str::to_owned),
        linked: routes.connect && !on,
        published_only,
    };
    // Also with no service manager: the file records the choice that `t3 status` shows.
    write_lan(Some(if routes.lan { "true" } else { "false" }))?;
    if let Some(host) = &before.host {
        eprintln!(
            "T3CODE_HOST={host} in service.env overrides the network choice. Remove it to apply it."
        );
    }

    let mut started = false;
    if !before.service.supported {
        print_serve_command("Background service unavailable.", routes.lan, base_dir);
    } else {
        if let Some(version) = version.filter(|_| newer) {
            println!("Keeping installed service version t3@{version}.");
        }
        if update && !interactive {
            println!("Updating T3 Code. Running agent turns will stop.");
        }
        let options = InstallOptions {
            allow_downgrade: false,
            start: true,
        };
        let reconciled = if newer {
            Ok(None)
        } else {
            reconcile(&service, home, options).await
        };
        const EXPLAINED: [&str; 2] = [
            "BootServicePrerequisiteError",
            "BootServiceUnsupportedError",
        ];
        let (change, failed) = match reconciled {
            Ok(change) => (change, None),
            Err(Failure::User(message)) => (None, Some(message)),
            Err(Failure::Error { tag, message }) if EXPLAINED.contains(&&*tag) => {
                (None, Some(message))
            }
            Err(error) => {
                undo.run().await?;
                return Err(error);
            }
        };
        let restart = restart || (unlink_failed && installed);
        if let Some(reason) = failed {
            let reason = format!("Service setup failed: {reason}");
            if installed {
                // The old service still runs on the old values, and a second server would clash
                // with it.
                undo.run().await?;
                let up = host_cli_hint("up", base_dir, &[]);
                println!("{reason} Fix that, then run `{up}` again.");
            } else {
                print_serve_command(&reason, routes.lan, base_dir);
            }
        } else if let Some(change) = change {
            println!("{}", change.shown(&service));
            started = change.installed == Installed::Done;
        } else if restart {
            let only_unlinked = !(changes || stopped);
            let question = "The running service still has T3 Connect on. Restart it? Running agent turns will stop.";
            if only_unlinked && interactive && confirm(question, true) != Some(true) {
                let command = host_cli_hint("service restart", base_dir, &[]);
                println!("Run `{command}` to turn T3 Connect off.");
            } else {
                if !interactive && !stopped {
                    println!("Restarting T3 Code. Running agent turns will stop.");
                }
                match service.restart() {
                    Ok(Restarted::Done) => started = true,
                    Ok(Restarted::Queued) => {
                        println!("Restart queued. This session will disconnect.");
                    }
                    Ok(Restarted::Skipped) => println!(
                        "The installed service was not restarted. Run `t3 service status` to see why."
                    ),
                    Err(error) => {
                        // The failed restart may have started it with the new values.
                        undo.run().await?;
                        let _ = service.restart();
                        return Err(error);
                    }
                }
            }
        }
    }
    let reached = if started && routes.connect && !on {
        cloud.wait_for_reachability().await
    } else {
        Ok(())
    };

    // From what took effect: a failed service step can undo a choice.
    let after = setup::read(&service, home)?;
    let took = Routes {
        connect: after.connect == Some(true),
        lan: after.lan,
    };
    println!(
        "\nThis machine\n{}\n\n{}",
        setup::format(&after, base_dir),
        next_steps(took, after.service.installed, base_dir)
    );
    reached
}

pub async fn run(args: &Args) -> Outcome {
    let access = Access {
        connect: args.given_flag("connect"),
        lan: args.given_flag("lan"),
        yes: args.flag("yes"),
        headless: args.flag("headless"),
    };
    set_up(args, &access).await
}
