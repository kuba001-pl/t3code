//! "Open in {editor}" (`OpenInPicker.tsx`, `remoteOpen.ts`, `editorIcons.ts`). On this computer the
//! server starts one of the editors it found; for another machine an editor of this computer opens
//! the folder over SSH.

use std::sync::OnceLock;

use gpui_kit::{
    AnyElement, App, Context, Div, IntoElement, ParentElement, Pixels, SharedString,
    StatefulInteractiveElement, Styled, div, img,
};
use serde_json::Value;

use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::right_panel::encode_component;
use crate::session::Session;
use crate::session::machine::Machine;
use crate::settings::store;
use crate::theme::Theme;
use crate::ui::icon;

/// `EDITORS` (`packages/contracts/src/editor.ts`), in order.
const EDITORS: [(&str, &str); 22] = [
    ("cursor", "Cursor"),
    ("trae", "Trae"),
    ("kiro", "Kiro"),
    ("vscode", "VS Code"),
    ("vscode-insiders", "VS Code Insiders"),
    ("vscodium", "VSCodium"),
    ("zed", "Zed"),
    ("antigravity", "Antigravity"),
    ("idea", "IntelliJ IDEA"),
    ("aqua", "Aqua"),
    ("clion", "CLion"),
    ("datagrip", "DataGrip"),
    ("dataspell", "DataSpell"),
    ("goland", "GoLand"),
    ("phpstorm", "PhpStorm"),
    ("pycharm", "PyCharm"),
    ("rider", "Rider"),
    ("rubymine", "RubyMine"),
    ("rustrover", "RustRover"),
    ("webstorm", "WebStorm"),
    ("file-manager", "Files"),
    ("devin", "Devin"),
];

pub fn label(id: &str) -> &'static str {
    let known = EDITORS.iter().find(|(editor, _)| *editor == id);
    known.map_or(t("Editor"), |(_, label)| t(label))
}

/// The editor's logo in its own colours; the file manager keeps the muted glyph.
pub fn mark(id: Option<&str>, size: Pixels, theme: &Theme) -> AnyElement {
    match id {
        None => icon("square-arrow-out-up-right", size, theme.muted_foreground).into_any_element(),
        Some("file-manager") => {
            icon("folder-closed", size, theme.muted_foreground).into_any_element()
        }
        Some(id @ ("trae" | "zed" | "devin")) => {
            icon(&format!("editor-{id}"), size, theme.foreground).into_any_element()
        }
        Some(id @ ("cursor" | "antigravity")) => crate::ui::driver_icon(id, size, theme),
        Some(id) => img(SharedString::from(format!("images/editor-{id}.svg")))
            .size(size)
            .flex_none()
            .into_any_element(),
    }
}

/// The editors with a link that opens a folder of another machine: id, commands, and the
/// JetBrains product code (the others' link scheme is their id).
const OVER_SSH: [(&str, &[&str], Option<&str>); 17] = [
    ("cursor", &["cursor"], None),
    ("vscode", &["code"], None),
    ("vscode-insiders", &["code-insiders"], None),
    ("vscodium", &["codium"], None),
    ("zed", &["zed", "zeditor"], None),
    ("idea", &["idea"], Some("IU")),
    ("aqua", &["aqua"], Some("QA")),
    ("clion", &["clion"], Some("CL")),
    ("datagrip", &["datagrip"], Some("DB")),
    ("dataspell", &["dataspell"], Some("DS")),
    ("goland", &["goland"], Some("GO")),
    ("phpstorm", &["phpstorm"], Some("PS")),
    ("pycharm", &["pycharm"], Some("PY")),
    ("rider", &["rider"], Some("RD")),
    ("rubymine", &["rubymine"], Some("RM")),
    ("rustrover", &["rustrover"], Some("RR")),
    ("webstorm", &["webstorm"], Some("WS")),
];

/// `useRemoteCapableEditors`: those installed here, looked up once; VS Code when none is.
fn installed_here() -> &'static [&'static str] {
    static FOUND: OnceLock<Vec<&str>> = OnceLock::new();
    FOUND.get_or_init(|| {
        let folders: Vec<_> = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        let installed = |command: &&str| folders.iter().any(|dir| dir.join(command).is_file());
        let found: Vec<_> = (OVER_SSH.iter())
            .filter(|(_, commands, _)| commands.iter().any(installed))
            .map(|(id, ..)| *id)
            .collect();
        if found.is_empty() {
            vec!["vscode"]
        } else {
            found
        }
    })
}

/// Where a machine's SSH server answers.
#[derive(Clone, Debug, PartialEq)]
pub struct SshHost {
    host: String,
    username: Option<String>,
}

/// `RemoteOpenState`: how a folder of a machine opens in an editor.
#[derive(Clone, Debug, PartialEq)]
pub enum OpensBy {
    Server,
    Ssh(SshHost),
    Nothing,
}

/// `buildRemoteOpenUrl`.
fn ssh_url(editor: &str, at: &SshHost, path: &str, is_file: bool) -> Option<String> {
    let (_, _, product) = OVER_SSH.iter().find(|(id, ..)| *id == editor)?;
    let posix = path.replace('\\', "/");
    if let Some(product) = product {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("h", &at.host)
            .append_pair("launchIde", "true")
            .append_pair("ideHint", product)
            .append_pair("projectHint", &posix);
        if let Some(username) = &at.username {
            query.append_pair("u", username);
        }
        let query = query.finish();
        return Some(format!("jetbrains://gateway/ssh/environment?{query}"));
    }
    let rooted = if posix.starts_with('/') {
        posix
    } else {
        format!("/{posix}")
    };
    let encode = |path: &str| {
        let parts: Vec<_> = path.split('/').map(encode_component).collect();
        parts.join("/")
    };
    if editor == "zed" {
        // Zed roots paths on the system drive.
        let on_system_drive = matches!(rooted.as_bytes(), [b'/', b'c' | b'C', b':', b'/', ..]);
        let path = encode(if on_system_drive {
            &rooted[3..]
        } else {
            &rooted
        });
        let host = encode_component(&at.host);
        let user = (at.username.as_ref()).map(|name| format!("{}@", encode_component(name)));
        return Some(format!(
            "zed://ssh/{}{host}{path}",
            user.unwrap_or_default()
        ));
    }
    let plain = match &at.username {
        Some(username) => format!("{username}@{}", at.host),
        None => at.host.clone(),
    };
    // Remote-SSH splits the destination on "+", so one with a "+" goes as hex-encoded JSON.
    let destination = if plain.contains('+') {
        let mut json = format!("{{\"hostName\":{}", Value::from(at.host.as_str()));
        if let Some(username) = &at.username {
            json.push_str(&format!(",\"user\":{}", Value::from(username.as_str())));
        }
        json.push('}');
        json.bytes().map(|byte| format!("{byte:02x}")).collect()
    } else {
        plain
    };
    Some(format!(
        "{editor}://vscode-remote/ssh-remote+{}{}{}",
        encode_component(&destination),
        encode(&rooted),
        if is_file { ":1:1" } else { "?windowId=_blank" }
    ))
}

/// What "Open in" offers for the current machine.
pub struct Choice {
    pub available: Vec<&'static str>,
    pub preferred: Option<&'static str>,
    pub by: OpensBy,
    machine: String,
}

impl Choice {
    pub fn can_open(&self) -> bool {
        self.preferred.is_some() && self.by != OpensBy::Nothing
    }

    pub fn label(&self) -> String {
        match self.preferred {
            Some(editor) => tr!("Open in {editor}", editor = label(editor)),
            None => t("Open in editor").into(),
        }
    }
}

/// In picker order, with the one used last (or else the first) as the preferred one.
fn choose(found: impl Fn(&str) -> bool, cx: &mut App) -> (Vec<&'static str>, Option<&'static str>) {
    let ids = EDITORS.iter().map(|(id, _)| *id);
    let available: Vec<_> = ids.filter(|id| found(id)).collect();
    let last = store::client_value("lastEditor", cx);
    let used_last = available.iter().find(|id| last == **id);
    let preferred = used_last.or_else(|| available.first()).copied();
    (available, preferred)
}

impl Machine {
    fn has_editor(&self, id: &str) -> bool {
        let found = self.server_config["availableEditors"].as_array();
        found.is_some_and(|found| found.iter().any(|editor| editor == id))
    }

    /// The folder menu's "reveal" works there.
    pub fn reveals_files(&self) -> bool {
        self.has_editor("file-manager") && self.server_config["shellRevealInFileManager"] == true
    }
}

impl Session {
    /// `clientHostEnvironmentAtom`: the current machine is the one this app runs on.
    pub fn on_this_machine(&self) -> bool {
        self.key == self.primary().key && self.saved.is_loopback()
    }

    /// `resolveRemoteOpenState`.
    pub fn opens_by(&self) -> OpensBy {
        if self.on_this_machine() {
            return OpensBy::Server;
        }
        let target = &self.server_config["remoteOpenTargets"][0];
        match target["host"].as_str() {
            Some(host) => OpensBy::Ssh(SshHost {
                host: host.to_owned(),
                username: target["username"].as_str().map(str::to_owned),
            }),
            None => OpensBy::Nothing,
        }
    }

    pub fn editor_choice(&self, cx: &mut App) -> Choice {
        let by = self.opens_by();
        let (available, preferred) = match by {
            OpensBy::Server => choose(|id| self.has_editor(id), cx),
            _ => choose(|id| installed_here().contains(&id), cx),
        };
        Choice {
            available,
            preferred,
            by,
            machine: self.saved.label.clone(),
        }
    }

    /// The editor the machine's own server would use.
    pub fn host_editor(&self, cx: &mut App) -> Option<&'static str> {
        choose(|id| self.has_editor(id), cx).1
    }

    /// Opens a path of the current machine in the preferred editor, as the "Open in" button does.
    pub fn open_in_preferred(&mut self, path: String, is_file: bool, cx: &mut Context<Self>) {
        let choice = self.editor_choice(cx);
        let Some(editor) = choice.preferred else {
            return;
        };
        if matches!(choice.by, OpensBy::Ssh(_)) {
            store::set_client(vec![("sshOpenHintSeen".into(), true.into())], cx);
        }
        self.open_with(editor, path, is_file, cx);
    }

    pub fn open_with(&mut self, editor: &str, path: String, is_file: bool, cx: &mut Context<Self>) {
        match self.opens_by() {
            OpensBy::Server => {
                let mut payload = serde_json::json!({ "cwd": path, "editor": editor });
                if editor == "file-manager" && is_file {
                    payload["reveal"] = true.into();
                }
                let failure = tr!("Could not open in {editor}", editor = label(editor));
                self.open_on_host(payload, failure, cx);
            }
            OpensBy::Ssh(host) => {
                if let Some(url) = ssh_url(editor, &host, &path, is_file) {
                    cx.open_url(&url);
                }
            }
            OpensBy::Nothing => {}
        }
    }

    /// `shell.openInEditor`; `failure` titles the toast that names the path when it fails.
    pub fn open_on_host(
        &mut self,
        payload: Value,
        failure: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let failure = failure.into();
        let path = payload["cwd"].as_str().unwrap_or_default().to_owned();
        let editor = label(payload["editor"].as_str().unwrap_or_default());
        self.rpc("shell.openInEditor", payload, cx, move |_, result, cx| {
            if result.is_err() {
                let toast = crate::toast::Toast::new(crate::toast::Kind::Error, failure);
                crate::toast::show(toast.description(path), cx);
            } else if !editor.is_empty() {
                crate::announce::announce(tr!("Opened in {editor}", editor), None, cx);
            }
        });
    }
}

/// The menu's rows: picking one makes it the preferred editor.
pub fn rows<T: 'static>(
    choice: &Choice,
    theme: &Theme,
    cx: &mut Context<T>,
    picked: impl Fn(&mut T, &mut Context<T>) + Clone + 'static,
) -> Div {
    let machine = &choice.machine;
    if choice.by == OpensBy::Nothing {
        let reason = tr!("No SSH route to {environment}", environment = machine);
        return div().child(menu::disabled_row(reason, theme));
    }
    if choice.available.is_empty() {
        return div().child(menu::disabled_row(t("No installed editors found"), theme));
    }
    let new_to_ssh =
        matches!(choice.by, OpensBy::Ssh(_)) && store::client_value("sshOpenHintSeen", cx) != true;
    let hint = new_to_ssh.then(|| {
        let hint = tr!(
            "Opens over SSH. Needs your key on {environment}",
            environment = machine
        );
        menu::disabled_row(hint, theme)
    });
    let chord = crate::keybindings::shortcut("editor.openFavorite", "mod+o", cx)
        .map(|spec| crate::keybindings::label(&spec));
    let preferred = choice.preferred;
    let rows = choice.available.iter().enumerate().map(|(index, editor)| {
        let editor = *editor;
        let picked = picked.clone();
        let chord = chord.clone().filter(|_| preferred == Some(editor));
        menu::row(("editor", index), theme)
            .child(div().mx(dp(-2.)).child(mark(Some(editor), dp(16.), theme)))
            .child(menu::Name(label(editor).into()))
            .children(chord.map(|chord| {
                div()
                    .ml_auto()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(chord)
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                store::set_client(vec![("lastEditor".into(), Value::from(editor))], cx);
                picked(this, cx);
                cx.notify();
            }))
    });
    div().children(rows).children(hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The links `buildRemoteOpenUrl` makes.
    #[test]
    fn opens_folders_over_ssh() {
        let host = |host: &str, username: Option<&str>| SshHost {
            host: host.into(),
            username: username.map(str::to_owned),
        };
        let open =
            |editor, at: &SshHost, path, is_file| ssh_url(editor, at, path, is_file).unwrap();
        let cabin = host("cabin.local", Some("me"));
        assert_eq!(
            open("vscode", &cabin, "/home/me/a b", false),
            "vscode://vscode-remote/ssh-remote+me%40cabin.local/home/me/a%20b?windowId=_blank"
        );
        assert_eq!(
            open("cursor", &host("cabin", None), "C:\\work\\x.rs", true),
            "cursor://vscode-remote/ssh-remote+cabin/C%3A/work/x.rs:1:1"
        );
        assert_eq!(
            open("zed", &cabin, "C:\\work", false),
            "zed://ssh/me@cabin.local/work"
        );
        assert_eq!(
            open("idea", &cabin, "/srv/x", false),
            "jetbrains://gateway/ssh/environment?h=cabin.local&launchIde=true&ideHint=IU&projectHint=%2Fsrv%2Fx&u=me"
        );
        let hex: String = (br#"{"hostName":"cabin","user":"a+b"}"#.iter())
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            open("vscode", &host("cabin", Some("a+b")), "/x", false),
            format!("vscode://vscode-remote/ssh-remote+{hex}/x?windowId=_blank")
        );
        assert_eq!(ssh_url("file-manager", &cabin, "/x", false), None);
    }
}
