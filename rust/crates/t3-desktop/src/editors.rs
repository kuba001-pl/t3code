//! "Open in {editor}" (`OpenInPicker.tsx`, `editorIcons.ts`): the editors the server found, their
//! logos, and the one used last.

use gpui_kit::{
    AnyElement, App, Context, Div, IntoElement, ParentElement, Pixels, SharedString,
    StatefulInteractiveElement, Styled, div, img, px,
};
use serde_json::Value;

use crate::menu;
use crate::session::Session;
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
    known.map_or("Editor", |(_, label)| label)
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

impl Session {
    /// The installed editors in picker order, and the one "Open in" uses.
    pub fn editors(&self, cx: &mut App) -> (Vec<&'static str>, Option<&'static str>) {
        let found = &self.server_config["availableEditors"];
        let available: Vec<&'static str> = EDITORS
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| {
                let mut found = found.as_array().into_iter().flatten();
                found.any(|editor| editor == id)
            })
            .collect();
        let last = store::client_value("lastEditor", cx);
        let preferred = available
            .iter()
            .find(|id| last == **id)
            .or_else(|| available.first())
            .copied();
        (available, preferred)
    }
}

/// The menu's rows: picking one makes it the preferred editor.
pub fn rows<T: 'static>(
    editors: &[&'static str],
    preferred: Option<&str>,
    theme: &Theme,
    cx: &mut Context<T>,
    picked: impl Fn(&mut T, &mut Context<T>) + Clone + 'static,
) -> Div {
    if editors.is_empty() {
        return div().child(menu::disabled_row("No installed editors found", theme));
    }
    let chord = crate::keybindings::shortcut("editor.openFavorite", "mod+o", cx)
        .map(|spec| crate::keybindings::label(&spec));
    div().children(editors.iter().enumerate().map(|(index, editor)| {
        let editor = *editor;
        let picked = picked.clone();
        let chord = chord.clone().filter(|_| preferred == Some(editor));
        menu::row(("editor", index), theme)
            .child(div().mx(px(-2.)).child(mark(Some(editor), px(16.), theme)))
            .child(label(editor))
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
    }))
}
