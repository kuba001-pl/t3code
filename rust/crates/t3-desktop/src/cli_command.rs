//! The `t3` command this app puts into the user's terminals (`DesktopCliCommand.ts`,
//! `CliCommandSettingsRow.tsx`). Its own `t3` does the work (`cli/app_command.rs`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, Global, IntoElement as _,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, StyledText,
    div,
};
use serde::Deserialize;

use crate::app_update::{Line, ask};
use crate::i18n::{meaning, t};
use crate::local_server::{self, Home, last_started_version};
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::theme::Theme;
use crate::toast::{self, Kind, Toast};
use crate::ui::icon;

/// `DesktopCliCommandState`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CommandState {
    installed_path: Option<String>,
    on_path: bool,
    shadowed_by: Option<String>,
    setup_file: Option<String>,
    setup_added: bool,
}

pub struct CliCommand {
    home: Home,
    /// Unknown while the app does not run from where releases are installed.
    state: Option<CommandState>,
    busy: bool,
}

struct Shown(Entity<CliCommand>);

impl Global for Shown {}

#[derive(Clone, Copy)]
enum Action {
    Install,
    Uninstall,
    AddToPath,
}

pub fn start(cx: &mut App) {
    let Some(home) = Home::own() else {
        return;
    };
    let is_fresh = last_started_version(&home.state).is_none() && !home.has_settings();
    let command = cx.new(|_| CliCommand {
        home,
        state: None,
        busy: false,
    });
    cx.observe(&command, |_, cx| cx.refresh_windows()).detach();
    cx.set_global(Shown(command.clone()));
    let Some(mut status) = local_server::status(cx) else {
        return;
    };
    // By then the home is there, and what the login shell has on PATH is known.
    let ready = crate::bridge::spawn(async move {
        let ready =
            |status: &local_server::Status| matches!(status, local_server::Status::Ready(_));
        status.wait_for(ready).await.is_ok()
    });
    cx.spawn(async move |cx| {
        if ready.await == Some(true) {
            let step = if is_fresh { "first-launch" } else { "launch" };
            command.update(cx, |command, cx| command.ask(step, None, cx));
        }
    })
    .detach();
}

/// Asks again how it is, since a terminal can change it too.
pub fn refresh(cx: &mut App) {
    if let Some(Shown(command)) = cx.try_global::<Shown>() {
        let command = command.clone();
        command.update(cx, |command, cx| command.ask("state", None, cx));
    }
}

impl CliCommand {
    fn ask(&mut self, step: &str, failure: Option<&'static str>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        let mut answers = ask("command", &self.home, &[step]);
        cx.spawn(async move |this, cx| {
            let answer = answers.recv().await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                cx.notify();
                match (answer, failure) {
                    (Some(Line::Command { state }), _) => this.state = Some(state),
                    (Some(Line::Failed { message }), Some(title)) => {
                        toast::show(Toast::new(Kind::Error, title).description(message), cx);
                    }
                    (Some(Line::Failed { message }), None) => {
                        eprintln!("the t3 command: {message}");
                    }
                    _ => {}
                }
            });
        })
        .detach();
    }

    fn run(&mut self, action: Action, cx: &mut Context<Self>) {
        let (step, failure) = match action {
            Action::Install => ("install", t("Could not install t3")),
            Action::Uninstall => ("uninstall", t("Could not remove t3")),
            Action::AddToPath => ("add-to-path", t("Could not add t3 to PATH")),
        };
        self.ask(step, Some(failure), cx);
    }
}

fn description(state: &CommandState) -> String {
    if let Some(path) = &state.shadowed_by {
        return tr!(
            "Another t3 at {path} runs first in a new terminal. Remove it to use T3 Code's.",
            path
        );
    }
    let Some(path) = &state.installed_path else {
        return t("Run T3 Code's CLI as `t3` from any terminal.").to_owned();
    };
    match &state.setup_file {
        _ if state.on_path => tr!("Installed at {path}. Open a new terminal to use it.", path),
        Some(file) if state.setup_added => tr!(
            "Installed at {path} and added to PATH in {file}. Open a new terminal to use it.",
            path,
            file
        ),
        Some(_) => tr!("Installed at {path}, which is not on your PATH yet.", path),
        None => tr!(
            "Installed at {path}, which is not on your PATH yet. Add its folder to your PATH to run `t3`.",
            path
        ),
    }
}

/// `CliPathSetup` of the welcome page: the command is there, but its folder is not on PATH.
pub fn welcome_row(theme: &Theme, cx: &App) -> Option<AnyElement> {
    let command = cx.try_global::<Shown>()?.0.clone();
    let CliCommand { state, busy, .. } = command.read(cx);
    let state = state.as_ref()?;
    let file = state.setup_file.as_ref()?;
    let pieces = if state.setup_added {
        tr_pieces!("Added to {}. Open a new terminal to use t3.", _ = file)
    } else {
        tr_pieces!("Use t3 from any terminal. Adds one line to {}.", _ = file)
    };
    let (mut text, mut code) = (String::new(), Vec::new());
    for piece in pieces {
        let start = text.len();
        text.push_str(&piece.text);
        if piece.mark.is_some() && piece.text == "t3" {
            code.push((start..text.len(), crate::prefs::mono_font()));
        }
    }
    let label = div()
        .flex_1()
        .min_w_0()
        .text_sm()
        .text_color(theme.muted_foreground)
        .child(StyledText::new(text).with_font_family_overrides(code));
    let busy = *busy;
    let add = (!state.setup_added).then(|| {
        widgets::outline_button("welcome-cli-path", None, t("Add to PATH"), true, theme)
            .when(busy, |button| button.opacity(0.64).cursor_default())
            .when(!busy, |button| {
                button.on_click(move |_, _, cx| {
                    command.update(cx, |command, cx| command.run(Action::AddToPath, cx));
                })
            })
    });
    let row = div()
        .flex()
        .items_center()
        .gap_3()
        .min_h(dp(40.))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(dp(20.))
                .child(icon("terminal", dp(16.), theme.muted_foreground)),
        )
        .child(label)
        .children(add);
    Some(row.into_any_element())
}

/// The row on the About page, when this app can have the command.
pub fn row(title: SharedString, theme: &Theme, cx: &App) -> Option<AnyElement> {
    let command = cx.try_global::<Shown>()?.0.clone();
    let CliCommand { state, busy, .. } = command.read(cx);
    let state = state.as_ref()?;
    let is_installed = state.installed_path.is_some();
    let button = |id: &'static str, label: &'static str, locked: bool, action: Action| {
        let command = command.clone();
        widgets::outline_button(id, None, label, true, theme)
            .when(locked, |button| button.opacity(0.64).cursor_default())
            .when(!locked, |button| {
                button.on_click(move |_, _, cx| {
                    command.update(cx, |command, cx| command.run(action, cx));
                })
            })
    };
    let main = if is_installed {
        let label = meaning(0x9fcb_a6ab_75be_131d, "Remove");
        button("cli-command-remove", label, *busy, Action::Uninstall)
    } else {
        let label = meaning(0x5a71_41d3_0e27_2792, "Install");
        let locked = *busy || state.shadowed_by.is_some();
        button("cli-command-install", label, locked, Action::Install)
    };
    let needs_path = state.setup_file.is_some() && !state.setup_added;
    let controls = div()
        .flex()
        .gap_2()
        .when(needs_path, |controls| {
            let label = t("Add to PATH");
            controls.child(button("cli-command-path", label, *busy, Action::AddToPath))
        })
        .child(main);
    let row = Row::new(title)
        .description(description(state))
        .control(controls);
    Some(row.render(theme).into_any_element())
}
