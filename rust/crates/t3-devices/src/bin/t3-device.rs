//! `t3-device`: the device verbs agents run, over any backend.
//!
//! A bound launcher sets `T3_DEVICE_BACKEND` and `T3_DEVICE` so an agent only
//! types the verb: `t3-device snapshot`, `t3-device tap @e3`.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use t3_devices::{BackendKind, Button, DeviceBackend, Error, Input, Swipe, Target};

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
    #[command(subcommand)]
    verb: Verb,
}

#[derive(Subcommand)]
enum Verb {
    /// Whether this host can run devices on the backend, and what is missing.
    Readiness,
    /// Devices, booted or not.
    List,
    /// Boot the device (an AVD, an x86sim device or preset alias) and wait until it is usable.
    Boot,
    Shutdown,
    /// Open an app: an Android package (or package/activity) or a bundle id.
    Launch {
        app: String,
    },
    /// The accessibility tree, with refs (@e3) that tap and type take.
    Snapshot,
    /// Tap a ref (`tap @e3`) or a point (`tap 540 1200`).
    Tap {
        target: String,
        y: Option<f64>,
    },
    /// Type into the focused field, or into a ref or point given with --into.
    Type {
        text: String,
        #[arg(long)]
        into: Option<Target>,
    },
    /// `swipe up|down|left|right` (the finger's direction) or `swipe X1 Y1 X2 Y2`.
    Swipe {
        #[arg(num_args = 1..=4, allow_negative_numbers = true)]
        args: Vec<String>,
        #[arg(long, default_value_t = 300)]
        ms: u32,
    },
    /// home, back, app-switcher, lock, volume-up, volume-down, enter.
    Press {
        button: Button,
    },
    /// Save a PNG of the screen.
    Screenshot {
        out: PathBuf,
    },
    /// Record the screen to an MP4.
    Record {
        out: PathBuf,
        #[arg(long, default_value_t = 5)]
        secs: u32,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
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
        Verb::Launch { app } => {
            backend.launch(id()?, &app).await?;
            done(json!({ "app": app }), format!("launched {app}"))
        }
        Verb::Snapshot => {
            let snapshot = backend.snapshot(id()?).await?;
            let text = snapshot.to_text();
            Ok((to_json(&snapshot), text))
        }
        Verb::Tap { target, y } => {
            let target = match y {
                Some(y) => Target::Point {
                    x: target
                        .parse()
                        .map_err(|_| Error::Invalid(format!("bad x {target:?}")))?,
                    y,
                },
                None => target.parse().map_err(Error::Invalid)?,
            };
            input(backend, id()?, Input::Tap { target }).await
        }
        Verb::Type { text, into } => input(backend, id()?, Input::Type { text, into }).await,
        Verb::Swipe { args, ms } => {
            let swipe = match args.as_slice() {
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
            };
            input(backend, id()?, Input::Swipe { swipe }).await
        }
        Verb::Press { button } => input(backend, id()?, Input::Press { button }).await,
        Verb::Screenshot { out } => {
            let frame = backend.screenshot(id()?).await?;
            tokio::fs::write(&out, &frame.png).await?;
            let path = out.display().to_string();
            let text = format!("{path} ({}x{})", frame.width, frame.height);
            done(
                json!({ "path": path, "width": frame.width, "height": frame.height }),
                text,
            )
        }
        Verb::Record { out, secs } => {
            backend.record(id()?, &out, secs).await?;
            let path = out.display().to_string();
            done(json!({ "path": path, "secs": secs }), path)
        }
    }
}

async fn input(
    backend: &dyn DeviceBackend,
    id: &str,
    input: Input,
) -> Result<(Value, String), Error> {
    backend.input(id, &input).await?;
    Ok((json!({ "input": input }), "ok\n".into()))
}

fn to_json(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}
