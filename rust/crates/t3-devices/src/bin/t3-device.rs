//! `t3-device`: the device verbs agents run, over any backend, in agent-device's vocabulary
//! (`open`, `snapshot -i`, `press @e3`, `fill @e5 text`, `screenshot`, `record start|stop`, ...),
//! so T3 Code's agent instructions, written for agent-device, hold for every device.
//!
//! A bound launcher sets `T3_DEVICE_BACKEND` and `T3_DEVICE` so an agent only types the verb:
//! `agent-device snapshot -i`, `agent-device press @e3`. On the agent-device backend (macOS
//! simulators) the verbs go to agent-device itself.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};
use t3_devices::{
    AgentDeviceBackend, BackendKind, Button, DeviceBackend, Error, Input, Setting, Swipe, Target,
};

const WORKFLOW: &str = "\
A device session, step by step:

1. Open the app: open <bundle-or-package-id> (apps lists them). --relaunch restarts it; \
open <app> <url> opens a deep link in it; --metro-port <port> lets an Android device reach \
a Metro bundler on this machine.
2. Read the screen: snapshot -i lists what can be acted on, each with a ref like @e3. Refs \
stay valid until the screen changes; take a new snapshot after every action that changes it.
3. Act: press @e3 taps it, fill @e5 \"text\" taps a field and types into it, type \"text\" \
types into the focused field, swipe up|down|left|right scrolls, home, back and app-switcher \
press those buttons. Add --settle to wait until the screen stops changing.
4. Handle system prompts: alert accept or alert dismiss.
5. Check the result: screenshot <path.png> saves the screen (Apple simulators save 1x \
points; --pixel-density <n> saves n pixels per point), or snapshot -i again.
6. Record a run: record start --scope device <path.mp4>, the steps, then record stop.

Settings: settings appearance light|dark, settings text-size <size>, \
settings permission grant|revoke <name> [--app <id>] (defaults to the app in front).
Install a build: install <app> <path-to-.app-or-.apk>.";

#[derive(Parser)]
#[command(
    version,
    about = "Drive simulators and emulators: x86sim (Apple on Linux), android (adb), agent-device"
)]
struct Cli {
    /// x86sim, android, or agent-device.
    #[arg(
        long,
        short,
        global = true,
        env = "T3_DEVICE_BACKEND",
        default_value = "android"
    )]
    backend: BackendKind,
    /// The device every per-device verb acts on.
    #[arg(long, short, global = true, env = "T3_DEVICE")]
    device: Option<String>,
    /// Print one JSON object: {"ok": true, ...} or {"ok": false, "error", "kind"}.
    #[arg(long, global = true)]
    json: bool,
    /// agent-device's target flags. A bound command already targets its device, so these are
    /// accepted and ignored.
    #[arg(long, global = true, hide = true)]
    platform: Option<String>,
    #[arg(long, global = true, hide = true)]
    udid: Option<String>,
    #[arg(long, global = true, hide = true)]
    serial: Option<String>,
    #[arg(long, global = true, hide = true)]
    config: Option<String>,
    #[arg(long, global = true, hide = true)]
    session: Option<String>,
    #[command(subcommand)]
    verb: Verb,
}

#[derive(Subcommand, Debug, PartialEq)]
enum Verb {
    /// Whether this host can run devices on the backend, and what is missing.
    Readiness,
    /// Devices, booted or not.
    List,
    /// Boot the device (an AVD, an x86sim device or preset alias) and wait until it is usable.
    Boot,
    Shutdown,
    /// Open an app, or a deep link in it: open <bundle-or-package-id> [url].
    #[command(alias = "launch")]
    Open {
        app: String,
        /// A deep link to open in the app.
        url: Option<String>,
        /// Stop the app first if it is running.
        #[arg(long)]
        relaunch: bool,
        /// The port of a Metro bundler on this machine the app should reach.
        #[arg(long)]
        metro_port: Option<u16>,
    },
    /// Installed apps.
    Apps,
    /// The accessibility tree, with refs (@e3) that press and fill take.
    Snapshot {
        /// Only elements that can be acted on, as a flat list.
        #[arg(short, long)]
        interactive: bool,
    },
    /// Tap a ref (press @e3), a point in device pixels (press 540 1200), or a button
    /// (press home).
    #[command(alias = "tap", alias = "click")]
    Press {
        #[arg(num_args = 1..=2, required = true)]
        target: Vec<String>,
        /// Wait until the screen stops changing.
        #[arg(long)]
        settle: bool,
    },
    /// Tap a field and type into it: fill @e5 "text".
    Fill {
        target: String,
        text: String,
        #[arg(long)]
        settle: bool,
    },
    /// Type into the focused field, or into a ref or point given with --into.
    Type {
        text: String,
        #[arg(long)]
        into: Option<Target>,
        #[arg(long)]
        settle: bool,
    },
    /// `swipe up|down|left|right` (the finger's direction) or `swipe X1 Y1 X2 Y2`.
    Swipe {
        #[arg(num_args = 1..=4, allow_negative_numbers = true)]
        args: Vec<String>,
        #[arg(long, default_value_t = 300)]
        ms: u32,
        #[arg(long)]
        settle: bool,
    },
    /// Press the home button.
    Home,
    /// Press back.
    Back,
    /// Open the app switcher.
    AppSwitcher,
    /// Answer the system prompt on screen: alert accept|dismiss.
    Alert {
        action: AlertAction,
    },
    /// Change a device setting.
    Settings {
        #[command(subcommand)]
        setting: SettingsVerb,
    },
    /// Save a PNG of the screen.
    Screenshot {
        out: PathBuf,
        /// Pixels per point on Apple simulators (3 on most iPhones); they save 1x points
        /// without it.
        #[arg(long)]
        pixel_density: Option<u32>,
    },
    /// Record the screen: record start [--scope device] <path.mp4>, then record stop.
    Record {
        #[command(subcommand)]
        action: RecordVerb,
    },
    /// Install a build: install <app> <path-to-.app-or-.apk>.
    Install {
        app: String,
        path: PathBuf,
    },
    /// How a device session goes, step by step (help workflow).
    #[command(long_about = WORKFLOW)]
    Workflow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum AlertAction {
    Accept,
    Dismiss,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Appearance {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum Grant {
    Grant,
    Revoke,
}

#[derive(Subcommand, Debug, PartialEq)]
enum SettingsVerb {
    /// settings appearance light|dark
    Appearance { mode: Appearance },
    /// settings text-size <size>: small, default, large, extra-large, ... (or a scale on Android)
    TextSize { size: String },
    /// settings permission grant|revoke <name>: camera, microphone, photos, location, ...
    Permission {
        action: Grant,
        name: String,
        /// The app; defaults to the one in front.
        #[arg(long)]
        app: Option<String>,
    },
}

#[derive(Subcommand, Debug, PartialEq)]
enum RecordVerb {
    /// record start [--scope device] <path.mp4>
    Start {
        out: PathBuf,
        /// What to record; only the device's screen is.
        #[arg(long, default_value = "device")]
        scope: String,
    },
    /// Stop the recording and save it.
    Stop,
}

impl Verb {
    /// Verbs that act on a device, which the agent-device backend hands to agent-device.
    fn is_agent_verb(&self) -> bool {
        !matches!(
            self,
            Self::Readiness | Self::List | Self::Boot | Self::Shutdown | Self::Workflow
        )
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // A bound launcher names itself, so help shows the command the agent runs.
    let mut command = Cli::command();
    if let Some(name) = std::env::var_os("T3_DEVICE_COMMAND").filter(|v| !v.is_empty()) {
        command = command.bin_name(name.to_string_lossy().into_owned());
    }
    let cli = match Cli::from_arg_matches(&command.get_matches()) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    };
    if cli.backend == BackendKind::AgentDevice
        && cli.verb.is_agent_verb()
        && let Some(device) = cli.device.as_deref()
    {
        let args = agent_device_args(std::env::args().skip(1));
        return match AgentDeviceBackend::discover()
            .passthrough(device, &args)
            .await
        {
            Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
            Err(err) => {
                eprintln!("t3-device: {err}");
                ExitCode::FAILURE
            }
        };
    }
    let backend = t3_devices::backend(cli.backend);
    match run(backend.as_ref(), cli.device.as_deref(), cli.verb).await {
        Ok((value, text)) => {
            if cli.json {
                let mut value = value;
                if let Value::Object(map) = &mut value {
                    map.insert("ok".into(), true.into());
                }
                println!("{value}");
            } else if !text.is_empty() {
                print!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            if cli.json {
                println!(
                    "{}",
                    json!({ "ok": false, "error": err.to_string(), "kind": err.kind() })
                );
            } else {
                eprintln!("t3-device: {err}");
            }
            ExitCode::FAILURE
        }
    }
}

/// The agent's arguments without this binary's own target flags, which agent-device gets from
/// the binding instead.
fn agent_device_args(args: impl Iterator<Item = String>) -> Vec<String> {
    const OWN: &[&str] = &[
        "--backend",
        "-b",
        "--device",
        "-d",
        "--platform",
        "--udid",
        "--serial",
        "--config",
        "--session",
    ];
    let mut out = Vec::new();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if OWN.contains(&arg.as_str()) {
            args.next();
            continue;
        }
        if OWN
            .iter()
            .any(|own| own.starts_with("--") && arg.starts_with(&format!("{own}=")))
        {
            continue;
        }
        out.push(arg);
    }
    out
}

/// What `press` was given.
#[derive(Debug, PartialEq)]
enum PressTarget {
    Tap(Target),
    Button(Button),
}

fn press_target(args: &[String]) -> Result<PressTarget, Error> {
    match args {
        [x, y] => {
            let n = |s: &String| {
                s.parse::<f64>()
                    .map_err(|_| Error::Invalid(format!("bad number {s:?}")))
            };
            Ok(PressTarget::Tap(Target::Point { x: n(x)?, y: n(y)? }))
        }
        [one] => {
            if let Ok(target) = one.parse::<Target>() {
                return Ok(PressTarget::Tap(target));
            }
            one.parse::<Button>().map(PressTarget::Button).map_err(|_| {
                Error::Invalid(format!(
                    "press takes a snapshot ref (@e3), a point (540 1200) or a button (home, back), got {one:?}; run snapshot -i for refs"
                ))
            })
        }
        _ => Err(Error::Invalid(
            "press takes a ref, a point or a button".into(),
        )),
    }
}

/// Labels of the buttons that accept or dismiss a system prompt, most specific first.
fn alert_labels(action: AlertAction) -> &'static [&'static str] {
    match action {
        AlertAction::Accept => &[
            "Allow While Using App",
            "While using the app",
            "Allow Once",
            "Only this time",
            "Allow",
            "OK",
            "Accept",
            "Continue",
            "Yes",
        ],
        AlertAction::Dismiss => &[
            "Don't Allow",
            "Don’t Allow",
            "Don't allow",
            "Deny",
            "Not Now",
            "Cancel",
            "Dismiss",
            "No",
            "Close",
        ],
    }
}

/// Waits until two screenshots in a row match (up to three seconds).
async fn settle(backend: &dyn DeviceBackend, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut last: Option<Vec<u8>> = None;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let Ok(frame) = backend.screenshot(id).await else {
            return;
        };
        if last.as_ref() == Some(&frame.png) {
            return;
        }
        last = Some(frame.png);
    }
}

/// Runs a verb; returns its JSON payload and its human-readable text.
async fn run(
    backend: &dyn DeviceBackend,
    device: Option<&str>,
    verb: Verb,
) -> Result<(Value, String), Error> {
    let id = || {
        device.ok_or_else(|| Error::Invalid("say which device: --device ID (or T3_DEVICE)".into()))
    };
    let done = |value: Value, text: String| Ok((value, text + "\n"));
    match verb {
        Verb::Readiness => {
            let readiness = backend.readiness().await;
            let mut text = format!(
                "{}: {}\n",
                readiness.backend,
                if readiness.ready {
                    "ready"
                } else {
                    "not ready"
                }
            );
            for check in &readiness.checks {
                text += &format!("  {:?} {}: {}\n", check.level, check.name, check.detail);
                if let Some(fix) = &check.fix {
                    text += &format!("    fix: {fix}\n");
                }
            }
            Ok((to_json(&readiness), text))
        }
        Verb::List => {
            let devices = backend.list().await?;
            let text: String = devices
                .iter()
                .map(|d| {
                    let state = if d.booted { "booted" } else { "off" };
                    let os = d.os_version.as_deref().unwrap_or("-");
                    format!("{}\t{}\t{:?}\t{os}\t{state}\n", d.id, d.name, d.platform)
                })
                .collect();
            Ok((json!({ "devices": devices }), text))
        }
        Verb::Boot => {
            let device = backend.boot(id()?).await?;
            let text = format!("booted {} ({})", device.id, device.name);
            done(json!({ "device": device }), text)
        }
        Verb::Shutdown => {
            backend.shutdown(id()?).await?;
            done(json!({}), "shut down".into())
        }
        Verb::Open {
            app,
            url,
            relaunch,
            metro_port,
        } => {
            let id = id()?;
            if let Some(port) = metro_port {
                backend.reach_host_port(id, port).await?;
            }
            if relaunch {
                backend.relaunch(id, &app).await?;
            } else if url.is_none() {
                backend.launch(id, &app).await?;
            }
            if let Some(url) = &url {
                backend.open_url(id, url, Some(&app)).await?;
            }
            let text = match &url {
                Some(url) => format!("opened {url} in {app}"),
                None => format!("opened {app}"),
            };
            done(json!({ "app": app, "url": url }), text)
        }
        Verb::Apps => {
            let apps = backend.apps(id()?).await?;
            let text = apps.iter().map(|a| format!("{a}\n")).collect();
            Ok((json!({ "apps": apps }), text))
        }
        Verb::Snapshot { interactive } => {
            let mut snapshot = backend.snapshot(id()?).await?;
            if interactive {
                snapshot = snapshot.interactive();
            }
            let text = snapshot.to_text();
            Ok((to_json(&snapshot), text))
        }
        Verb::Press { target, settle: s } => {
            let id = id()?;
            let input = match press_target(&target)? {
                PressTarget::Tap(target) => Input::Tap { target },
                PressTarget::Button(button) => Input::Press { button },
            };
            act(backend, id, input, s).await
        }
        Verb::Fill {
            target,
            text,
            settle: s,
        } => {
            let into = Some(target.parse().map_err(Error::Invalid)?);
            act(backend, id()?, Input::Type { text, into }, s).await
        }
        Verb::Type {
            text,
            into,
            settle: s,
        } => act(backend, id()?, Input::Type { text, into }, s).await,
        Verb::Swipe {
            args,
            ms,
            settle: s,
        } => {
            let swipe = parse_swipe(&args, ms)?;
            act(backend, id()?, Input::Swipe { swipe }, s).await
        }
        Verb::Home => {
            let input = Input::Press {
                button: Button::Home,
            };
            act(backend, id()?, input, false).await
        }
        Verb::Back => {
            let input = Input::Press {
                button: Button::Back,
            };
            act(backend, id()?, input, false).await
        }
        Verb::AppSwitcher => {
            let input = Input::Press {
                button: Button::AppSwitcher,
            };
            act(backend, id()?, input, false).await
        }
        Verb::Alert { action } => {
            let id = id()?;
            let snapshot = backend.snapshot(id).await?;
            let node = snapshot.find_label(alert_labels(action)).ok_or_else(|| {
                Error::Invalid(
                    "no system prompt with an answer button is on screen; run snapshot -i".into(),
                )
            })?;
            let label = node.label.clone().unwrap_or_default();
            // The snapshot just taken is the one the ref resolves against.
            let input = Input::Tap {
                target: Target::Ref(node.reference.clone()),
            };
            backend.input(id, &input).await?;
            done(json!({ "pressed": label }), format!("pressed \"{label}\""))
        }
        Verb::Settings { setting } => {
            let id = id()?;
            let setting = match setting {
                SettingsVerb::Appearance { mode } => Setting::Appearance {
                    dark: mode == Appearance::Dark,
                },
                SettingsVerb::TextSize { size } => Setting::TextSize(size),
                SettingsVerb::Permission { action, name, app } => {
                    let app = match app {
                        Some(app) => app,
                        None => backend.snapshot(id).await?.app.ok_or_else(|| {
                            Error::Invalid(
                                "no app is in front; pass --app <bundle-or-package-id>".into(),
                            )
                        })?,
                    };
                    Setting::Permission {
                        grant: action == Grant::Grant,
                        name,
                        app,
                    }
                }
            };
            backend.settings(id, &setting).await?;
            done(json!({}), "ok".into())
        }
        Verb::Screenshot { out, pixel_density } => {
            let frame = backend.screenshot_at(id()?, pixel_density).await?;
            tokio::fs::write(&out, &frame.png).await?;
            let path = out.display().to_string();
            let text = format!("{path} ({}x{})", frame.width, frame.height);
            done(
                json!({ "path": path, "width": frame.width, "height": frame.height }),
                text,
            )
        }
        Verb::Record { action } => match action {
            RecordVerb::Start { out, scope } => {
                if scope != "device" {
                    return Err(Error::Invalid(format!(
                        "record --scope {scope} is not supported here; use --scope device"
                    )));
                }
                backend.record_start(id()?, &out).await?;
                let path = out.display().to_string();
                done(
                    json!({ "path": path }),
                    format!("recording to {path}; run record stop to finish"),
                )
            }
            RecordVerb::Stop => {
                let out = backend.record_stop(id()?).await?;
                let path = out.display().to_string();
                done(json!({ "path": path }), format!("saved {path}"))
            }
        },
        Verb::Install { app, path } => {
            backend.install(id()?, &path).await?;
            done(json!({ "app": app }), format!("installed {app}"))
        }
        Verb::Workflow => Ok((json!({ "guide": WORKFLOW }), format!("{WORKFLOW}\n"))),
    }
}

fn parse_swipe(args: &[String], ms: u32) -> Result<Swipe, Error> {
    Ok(match args {
        [dir] => match dir.as_str() {
            "up" => Swipe::Up,
            "down" => Swipe::Down,
            "left" => Swipe::Left,
            "right" => Swipe::Right,
            _ => {
                return Err(Error::Invalid(format!(
                    "bad direction {dir:?}: up, down, left, right"
                )));
            }
        },
        [x1, y1, x2, y2] => {
            let n = |s: &String| {
                s.parse::<f64>()
                    .map_err(|_| Error::Invalid(format!("bad number {s:?}")))
            };
            Swipe::Line {
                from: (n(x1)?, n(y1)?),
                to: (n(x2)?, n(y2)?),
                ms,
            }
        }
        _ => {
            return Err(Error::Invalid(
                "swipe takes a direction or X1 Y1 X2 Y2".into(),
            ));
        }
    })
}

async fn act(
    backend: &dyn DeviceBackend,
    id: &str,
    input: Input,
    settle_after: bool,
) -> Result<(Value, String), Error> {
    backend.input(id, &input).await?;
    if settle_after {
        settle(backend, id).await;
    }
    Ok((json!({ "input": input }), "ok\n".into()))
}

fn to_json(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verb(line: &str) -> Verb {
        let args = std::iter::once("agent-device").chain(line.split_whitespace());
        Cli::try_parse_from(args)
            .unwrap_or_else(|e| panic!("{line}: {e}"))
            .verb
    }

    #[test]
    fn takes_the_ts_quick_start_commands() {
        assert_eq!(
            verb("open com.example.app --relaunch --metro-port 8081"),
            Verb::Open {
                app: "com.example.app".into(),
                url: None,
                relaunch: true,
                metro_port: Some(8081),
            }
        );
        assert_eq!(
            verb("open com.example.app myapp://settings"),
            Verb::Open {
                app: "com.example.app".into(),
                url: Some("myapp://settings".into()),
                relaunch: false,
                metro_port: None,
            }
        );
        assert_eq!(verb("snapshot -i"), Verb::Snapshot { interactive: true });
        assert_eq!(
            verb("press @e3 --settle"),
            Verb::Press {
                target: vec!["@e3".into()],
                settle: true
            }
        );
        assert_eq!(
            verb("fill @e5 text --settle"),
            Verb::Fill {
                target: "@e5".into(),
                text: "text".into(),
                settle: true
            }
        );
        assert_eq!(
            verb("alert accept"),
            Verb::Alert {
                action: AlertAction::Accept
            }
        );
        assert_eq!(
            verb("settings appearance dark"),
            Verb::Settings {
                setting: SettingsVerb::Appearance {
                    mode: Appearance::Dark
                }
            }
        );
        assert_eq!(
            verb("settings text-size large"),
            Verb::Settings {
                setting: SettingsVerb::TextSize {
                    size: "large".into()
                }
            }
        );
        assert_eq!(
            verb("settings permission grant camera"),
            Verb::Settings {
                setting: SettingsVerb::Permission {
                    action: Grant::Grant,
                    name: "camera".into(),
                    app: None
                }
            }
        );
        assert_eq!(
            verb("screenshot /tmp/shot.png --pixel-density 3"),
            Verb::Screenshot {
                out: "/tmp/shot.png".into(),
                pixel_density: Some(3)
            }
        );
        assert_eq!(
            verb("record start --scope device /tmp/run.mp4"),
            Verb::Record {
                action: RecordVerb::Start {
                    out: "/tmp/run.mp4".into(),
                    scope: "device".into()
                }
            }
        );
        assert_eq!(
            verb("record stop"),
            Verb::Record {
                action: RecordVerb::Stop
            }
        );
        assert_eq!(
            verb("install app /tmp/app.apk"),
            Verb::Install {
                app: "app".into(),
                path: "/tmp/app.apk".into()
            }
        );
        assert_eq!(verb("apps"), Verb::Apps);
        assert_eq!(verb("workflow"), Verb::Workflow);
    }

    #[test]
    fn ignores_agent_device_target_flags() {
        assert_eq!(
            verb("snapshot -i --platform android --serial emulator-5554 --session t3-x"),
            Verb::Snapshot { interactive: true }
        );
    }

    #[test]
    fn help_names_every_command_and_the_workflow() {
        let help = |args: &[&str]| match Cli::try_parse_from(
            std::iter::once("agent-device").chain(args.iter().copied()),
        ) {
            Err(e) if e.kind() == clap::error::ErrorKind::DisplayHelp => e.to_string(),
            other => panic!("{args:?}: {:?}", other.err()),
        };
        assert!(help(&["help", "workflow"]).contains("record start --scope device"));
        assert!(help(&["help", "press"]).contains("--settle"));
        assert!(help(&["help", "screenshot"]).contains("--pixel-density"));
    }

    #[test]
    fn press_takes_refs_points_and_buttons() {
        let s = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            press_target(&s(&["@e3"])).unwrap(),
            PressTarget::Tap(Target::Ref("@e3".into()))
        );
        assert_eq!(
            press_target(&s(&["540", "1200"])).unwrap(),
            PressTarget::Tap(Target::Point {
                x: 540.0,
                y: 1200.0
            })
        );
        assert_eq!(
            press_target(&s(&["home"])).unwrap(),
            PressTarget::Button(Button::Home)
        );
        assert!(press_target(&s(&["Login"])).is_err());
    }

    #[test]
    fn hands_agent_device_the_agents_words_only() {
        let args = [
            "--device",
            "X",
            "press",
            "@e3",
            "--settle",
            "--session=t3-y",
            "--platform",
            "ios",
        ]
        .map(str::to_owned);
        assert_eq!(
            agent_device_args(args.into_iter()),
            ["press", "@e3", "--settle"].map(str::to_owned)
        );
    }
}
