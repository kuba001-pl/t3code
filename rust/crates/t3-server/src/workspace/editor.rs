//! `shell.openInEditor` (`apps/server/src/process/externalLauncher.ts`, `EDITORS` in
//! `packages/contracts/src/editor.ts`) for Linux hosts: the editor's CLI, or the file manager
//! through `xdg-open`, started detached.

use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::OnceLock;

use serde_json::{Value, json};

use super::paths;

struct Editor {
    id: &'static str,
    commands: &'static [&'static str],
    base_args: &'static [&'static str],
    style: &'static str,
}

const EDITORS: &[Editor] = &[
    Editor {
        id: "cursor",
        commands: &["cursor"],
        base_args: &["--classic"],
        style: "goto",
    },
    Editor {
        id: "trae",
        commands: &["trae"],
        base_args: &[],
        style: "goto",
    },
    Editor {
        id: "kiro",
        commands: &["kiro"],
        base_args: &["ide"],
        style: "goto",
    },
    Editor {
        id: "vscode",
        commands: &["code"],
        base_args: &[],
        style: "goto",
    },
    Editor {
        id: "vscode-insiders",
        commands: &["code-insiders"],
        base_args: &[],
        style: "goto",
    },
    Editor {
        id: "vscodium",
        commands: &["codium"],
        base_args: &[],
        style: "goto",
    },
    Editor {
        id: "zed",
        commands: &["zed", "zeditor"],
        base_args: &[],
        style: "direct-path",
    },
    Editor {
        id: "antigravity",
        commands: &["antigravity-ide", "agy-ide"],
        base_args: &[],
        style: "goto",
    },
    Editor {
        id: "idea",
        commands: &["idea"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "aqua",
        commands: &["aqua"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "clion",
        commands: &["clion"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "datagrip",
        commands: &["datagrip"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "dataspell",
        commands: &["dataspell"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "goland",
        commands: &["goland"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "phpstorm",
        commands: &["phpstorm"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "pycharm",
        commands: &["pycharm"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "rider",
        commands: &["rider"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "rubymine",
        commands: &["rubymine"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "rustrover",
        commands: &["rustrover"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "webstorm",
        commands: &["webstorm"],
        base_args: &[],
        style: "line-column",
    },
    Editor {
        id: "file-manager",
        commands: &[],
        base_args: &[],
        style: "direct-path",
    },
    Editor {
        id: "devin",
        commands: &["devin-desktop"],
        base_args: &[],
        style: "goto",
    },
];

/// The decode defect for an unknown `editor`, as Effect Schema words it.
pub fn editor_decode_error() -> String {
    let ids: Vec<String> = EDITORS.iter().map(|e| format!("\"{}\"", e.id)).collect();
    format!("Expected {}\n  at [\"editor\"]", ids.join(" | "))
}

pub fn is_known(id: &str) -> bool {
    EDITORS.iter().any(|e| e.id == id)
}

pub(crate) fn which(command: &str) -> Option<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .filter(|d| !d.is_empty())
        .map(|d| format!("{d}/{command}"))
        .find(|candidate| {
            std::fs::metadata(candidate).is_ok_and(|m| {
                use std::os::unix::fs::PermissionsExt;
                m.is_file() && m.permissions().mode() & 0o111 != 0
            })
        })
}

/// `parseTargetPathAndPosition`: `file:12` or `file:12:3`.
fn parse_position(target: &str) -> Option<(String, String, Option<String>)> {
    let re = regex::Regex::new(r"^(.*?):(\d+)(?::(\d+))?$").expect("valid");
    let captures = re.captures(target)?;
    Some((
        captures[1].to_owned(),
        captures[2].to_owned(),
        captures.get(3).map(|m| m.as_str().to_owned()),
    ))
}

fn editor_args(
    editor: &Editor,
    target: &str,
    is_directory: bool,
    project_root: Option<&str>,
    position: Option<&Value>,
) -> Vec<String> {
    let parsed = match position {
        None => parse_position(target),
        Some(position) => position["line"].as_u64().map(|line| {
            (
                target.to_owned(),
                line.to_string(),
                position["column"].as_u64().map(|c| c.to_string()),
            )
        }),
    };
    let positioned = parsed.as_ref().map_or_else(
        || target.to_owned(),
        |(path, line, column)| match column {
            Some(column) => format!("{path}:{line}:{column}"),
            None => format!("{path}:{line}"),
        },
    );
    match editor.style {
        "goto" => {
            if is_directory {
                return vec!["--new-window".into(), target.into()];
            }
            if position.is_some() && target.split(':').any(|s| s.parse::<f64>().is_ok()) {
                return vec![target.into()];
            }
            if parsed.is_some() {
                vec!["--goto".into(), positioned]
            } else {
                vec![target.into()]
            }
        }
        "line-column" => match parsed {
            None => vec![target.into()],
            Some((path, line, column)) => {
                let mut args: Vec<String> =
                    project_root.map(|r| vec![r.to_owned()]).unwrap_or_default();
                args.extend(["--line".into(), line]);
                if let Some(column) = column {
                    args.extend([
                        "--column".into(),
                        (column.parse::<u64>().unwrap_or(1).saturating_sub(1)).to_string(),
                    ]);
                }
                args.push(path);
                args
            }
        },
        _ => vec![positioned],
    }
}

/// `shell.openInEditor`: `Ok` once the editor process started.
pub fn launch(input: &Value) -> Result<(), Value> {
    let editor_id = input["editor"].as_str().unwrap_or_default();
    let Some(editor) = EDITORS.iter().find(|e| e.id == editor_id) else {
        return Err(json!({"_tag": "ExternalLauncherUnknownEditorError", "editor": editor_id}));
    };
    let target = paths::expand_home(input["cwd"].as_str().unwrap_or_default());
    let project_root = input["projectRoot"].as_str().map(paths::expand_home);
    let mut position = input.get("position").cloned();
    if editor.id == "zed"
        && let Some(line) = position.as_ref().and_then(|p| p["line"].as_u64())
    {
        // Zed resolves existing paths before positions, so ambiguous spellings must stay literal.
        static NUMERIC_SEGMENT: OnceLock<regex::Regex> = OnceLock::new();
        let column = position.as_ref().and_then(|p| p["column"].as_u64());
        let positioned = match column.filter(|c| *c != 0) {
            Some(column) => format!("{target}:{line}:{column}"),
            None => format!("{target}:{line}"),
        };
        let numeric =
            NUMERIC_SEGMENT.get_or_init(|| regex::Regex::new(r":\d+(:|$)").expect("valid"));
        if numeric.is_match(&target) || std::fs::exists(positioned).unwrap_or(true) {
            position = Some(json!({}));
        }
    }
    let reveal = input["reveal"].as_bool() == Some(true);
    let (command, args) = if let Some(first) = editor.commands.first() {
        let Some(command) = editor.commands.iter().find_map(|c| which(c)) else {
            return Err(
                json!({"_tag": "ExternalLauncherCommandNotFoundError", "editor": editor.id, "command": first}),
            );
        };
        let is_directory =
            editor.style == "goto" && std::fs::metadata(&target).is_ok_and(|m| m.is_dir());
        let mut args: Vec<String> = editor.base_args.iter().map(|a| (*a).to_owned()).collect();
        args.extend(editor_args(
            editor,
            &target,
            is_directory,
            project_root.as_deref(),
            position.as_ref(),
        ));
        (command, args)
    } else {
        let graphical = ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|key| std::env::var(key).is_ok_and(|value| !value.trim().is_empty()));
        let Some(command) = which("xdg-open").filter(|_| graphical && has_directory_handler())
        else {
            return Err(
                json!({"_tag": "ExternalLauncherUnsupportedEditorError", "editor": editor.id}),
            );
        };
        if !reveal {
            (command, vec![target.clone()])
        } else {
            if !std::fs::exists(&target).unwrap_or(true) {
                return Err(
                    json!({"_tag": "ExternalLauncherRevealTargetMissingError", "editor": editor.id, "target": target}),
                );
            }
            if reveal_in_file_manager(&target) {
                return Ok(());
            }
            (command, vec![paths::dirname(&target)])
        }
    };
    let mut child = std::process::Command::new(&command)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| json!({"_tag": "ExternalLauncherSpawnError", "editor": editor.id, "command": command, "cause": {"name": "Error", "message": e.to_string()}}))?;
    // Reaps the editor CLI when it exits so each launch does not leave a zombie behind.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Runs a short helper and returns its stdout once it exits 0 within two seconds.
fn probe(command: &mut std::process::Command) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut text);
        let _ = send.send(text);
    });
    let text = receive.recv_timeout(std::time::Duration::from_secs(2));
    if text.is_err() {
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    text.ok().filter(|_| status.success())
}

/// `hasUsableLinuxDirectoryHandler`: xdg-open fails silently without an inode/directory handler.
fn has_directory_handler() -> bool {
    which("xdg-mime").is_some_and(|xdg_mime| {
        // Without DISPLAY, xdg-mime does not run `xprop -root` and start an on-demand Xwayland.
        probe(
            std::process::Command::new(xdg_mime)
                .args(["query", "default", "inode/directory"])
                .env_remove("DISPLAY"),
        )
        .is_some_and(|stdout| !stdout.trim().is_empty())
    })
}

/// `tryRevealLinuxItem`: selects the item through the FileManager1 D-Bus interface.
fn reveal_in_file_manager(target: &str) -> bool {
    let Some(gdbus) = which("gdbus") else {
        return false;
    };
    let absolute = paths::resolve(&[target]);
    probe(std::process::Command::new(gdbus).args([
        "call",
        "--session",
        "--dest",
        "org.freedesktop.FileManager1",
        "--object-path",
        "/org/freedesktop/FileManager1",
        "--method",
        "org.freedesktop.FileManager1.ShowItems",
        // File URLs percent-encode the double quotes and backslashes GVariant would interpret.
        &format!("[\"{}\"]", file_url(&absolute)),
        "",
    ]))
    .is_some()
}

/// `pathToFileURL(path).href` for an absolute POSIX path.
fn file_url(path: &str) -> String {
    let mut url = String::from("file://");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._/@!$&'()*+,;=:".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goto_and_line_column_args() {
        let vscode = EDITORS.iter().find(|e| e.id == "vscode").unwrap();
        assert_eq!(
            editor_args(vscode, "/a/b.ts:12:3", false, None, None),
            vec!["--goto", "/a/b.ts:12:3"]
        );
        let idea = EDITORS.iter().find(|e| e.id == "idea").unwrap();
        assert_eq!(
            editor_args(idea, "/a/b.ts:12:3", false, Some("/a"), None),
            vec!["/a", "--line", "12", "--column", "2", "/a/b.ts"]
        );
        assert!(editor_decode_error().starts_with("Expected \"cursor\" | \"trae\""));
        // Node's pathToFileURL: GVariant must never see a raw quote or backslash.
        assert_eq!(
            file_url("/a b/\"x\\y%#?é`{}<>|^[]@!$&()*+,;=~"),
            "file:///a%20b/%22x%5Cy%25%23%3F%C3%A9%60%7B%7D%3C%3E%7C%5E%5B%5D@!$&()*+,;=%7E"
        );
    }
}
