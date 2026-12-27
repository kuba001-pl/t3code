//! T3 Code native desktop client.

#[macro_use]
mod i18n;
mod activation;
mod activity;
mod add_project;
mod add_to_machine;
mod alert;
mod announce;
mod app_update;
mod approval;
mod assets;
mod attachment_view;
mod attachments;
#[cfg(automation)]
mod automation;
mod branch_toolbar;
mod bridge;
mod callouts;
mod chat_header;
mod chat_images;
mod chips;
mod citation;
mod cli_command;
mod clone_url;
mod code_block;
mod codex_directives;
mod composer;
mod context_menu;
mod copy_reference;
mod credentials;
mod custom_snooze;
mod device_float;
mod device_panel;
mod device_phone;
mod device_setup;
mod device_stream;
mod device_video;
mod dialog;
mod diff;
mod editors;
mod environments;
mod error_banner;
mod file_icons;
mod file_link;
mod files;
mod find;
mod force_stop;
mod frames;
mod grain;
mod guest_share;
mod highlight;
mod issues;
mod keybindings;
mod link_icon;
mod link_menu;
mod linked_items;
mod list_states;
mod local_server;
mod locale;
mod lucide;
mod math;
mod mcp_sign_in;
mod mentions;
mod menu;
mod message_footer;
mod minimap;
mod missing_folder;
mod model_name;
mod motion;
mod notify;
mod open_vsx;
mod palette;
mod peer_links;
mod permissions;
mod pictures;
mod plan_card;
mod pr_detail;
mod prefs;
mod preview;
mod project_groups;
mod project_icon;
mod provider_banner;
mod pull_requests;
mod qr;
mod reactions;
mod read_aloud;
mod reply;
mod right_panel;
mod saved_views;
mod sent_attachments;
mod sent_message;
mod session;
mod settings;
mod shine;
mod side_chat;
mod sidebar;
mod snooze;
mod sound;
mod stage;
mod standalone;
mod subagents;
mod table_copy;
mod terminal;
mod theme;
mod theme_add;
mod theme_editor;
mod theme_import;
mod theme_palette;
mod thread_details;
mod thread_end;
mod thread_groups;
mod thread_list;
mod thread_menu;
mod thread_move;
mod thread_order;
mod thread_pane;
mod thread_rename;
mod thread_view;
mod time;
mod timeline;
mod toast;
mod ui;
mod update_everything;
mod usage;
mod voice;
mod welcome;
mod work_log;
mod workflows;
mod workspace;
mod worktree_setup;

use crate::prefs::dp;
use gpui_kit::{
    App, AppContext, Bounds, TaskExt, TitlebarOptions, WindowAppearance, WindowBounds,
    WindowOptions, actions, px, size,
};
use theme::{Appearance, AppearanceMode, Theme};
use workspace::Workspace;

actions!(
    t3,
    [
        CycleAppearance,
        ToggleSidebar,
        ToggleRightPanel,
        ToggleRightPanelMaximized,
        CloseRightPanelSurface,
        NewRightPanelSurface,
        ToggleDiff,
        ToggleThreadDetails,
        TogglePalette,
        /// `filePicker.toggle` and `projectSearch.toggle`.
        ToggleFilePicker,
        ToggleProjectSearch,
        NewThread,
        NewLocalThread,
        NewScratchThread,
        /// `usage.open`.
        OpenUsage,
        SettleThread,
        /// `chat.find`.
        FindInThread,
        CiteSelection,
        PinThread,
        CopyReference,
        UndoThreadAction,
        OpenSettings,
        OpenFavoriteEditor
    ]
);

/// Runs one of the project's scripts from its own shortcut (`script.<id>.run`).
#[derive(Clone, PartialEq, gpui_kit::Action)]
#[action(namespace = t3, no_json)]
pub struct RunScript(pub String);

/// The built-in theme owning `appearance` (`t3code:theme-halves:v1`), or `None` for T3 Code.
pub fn theme_half(appearance: Appearance, cx: &mut App) -> Option<String> {
    let halves = settings::store::client_value("themeHalves", cx);
    let key = match appearance {
        Appearance::Dark => "dark",
        Appearance::Light => "light",
    };
    halves
        .get(key)
        .and_then(|id| id.as_str())
        .map(str::to_owned)
}

pub fn set_appearance(appearance: Appearance, cx: &mut App) {
    let mut syntax = None;
    let theme = theme_half(appearance, cx)
        .and_then(|id| {
            Theme::named(&id, appearance).or_else(|| {
                let saved = theme_palette::definition(&id, cx)?;
                let roles = theme_palette::colors_for(&saved, appearance)?;
                syntax = saved["syntax"]
                    .get(theme_palette::mode_key(appearance))
                    .cloned();
                Some(Theme::from_roles(&roles, appearance))
            })
        })
        .unwrap_or_else(|| Theme::new(appearance))
        .settled(prefs::contrast(), prefs::glass());
    theme.apply_to_components(syntax.as_ref(), cx);
    cx.set_global(theme);
    cx.refresh_windows();
}

/// The shown theme again, after a setting that its colours depend on changed.
pub fn repaint_theme(cx: &mut App) {
    if let Some(theme) = cx.try_global::<Theme>() {
        set_appearance(theme.appearance, cx);
    }
}

fn system_appearance(cx: &App) -> Appearance {
    match cx.window_appearance() {
        WindowAppearance::Light | WindowAppearance::VibrantLight => Appearance::Light,
        WindowAppearance::Dark | WindowAppearance::VibrantDark => Appearance::Dark,
    }
}

pub fn appearance_mode(cx: &App) -> AppearanceMode {
    cx.try_global::<AppearanceMode>()
        .copied()
        .unwrap_or(AppearanceMode::System)
}

pub fn set_appearance_mode(mode: AppearanceMode, cx: &mut App) {
    cx.set_global(mode);
    set_appearance(
        match mode {
            AppearanceMode::System => system_appearance(cx),
            AppearanceMode::Light => Appearance::Light,
            AppearanceMode::Dark => Appearance::Dark,
        },
        cx,
    );
}

/// `DEFAULT_KEYBINDINGS` (`packages/shared/src/keybindings.ts`) for the commands this client
/// has, as `(keystrokes, command, key context)`; `!terminalFocus` is the `Terminal` context.
/// Bound until the server's resolved list replaces them (`keybindings.rs`).
pub fn default_bindings() -> Vec<(&'static str, &'static str, Option<&'static str>)> {
    let mac = cfg!(target_os = "macos");
    let pick = |mac_key: &'static str, other: &'static str| if mac { mac_key } else { other };
    let terminal = Some("Terminal");
    let not_terminal = Some("!Terminal");
    let usage = Some(usage::CONTEXT);
    let picker = Some(composer::model_picker::CONTEXT);
    let not_picker = Some("!ModelPicker");
    vec![
        (pick("cmd-b", "ctrl-b"), "sidebar.toggle", None),
        (pick("cmd-alt-b", "ctrl-alt-b"), "rightPanel.toggle", None),
        (
            pick("cmd-k", "ctrl-k"),
            "commandPalette.toggle",
            not_terminal,
        ),
        (pick("cmd-f", "ctrl-f"), "chat.find", not_terminal),
        (pick("cmd-p", "ctrl-p"), "filePicker.toggle", not_terminal),
        (
            pick("cmd-shift-f", "ctrl-shift-f"),
            "projectSearch.toggle",
            not_terminal,
        ),
        (
            pick("cmd-shift-n", "ctrl-shift-n"),
            "chat.newLocal",
            not_terminal,
        ),
        (
            pick("cmd-alt-n", "ctrl-alt-n"),
            "chat.newWithoutProject",
            not_terminal,
        ),
        (
            pick("cmd-alt-shift-a", "ctrl-alt-shift-a"),
            "appearance.cycle",
            not_terminal,
        ),
        (pick("cmd-u", "ctrl-u"), "usage.open", not_terminal),
        (pick("cmd-s", "ctrl-s"), "composer.stash", not_terminal),
        (
            pick("cmd-shift-b", "ctrl-shift-b"),
            "threadPanel.toggle",
            not_terminal,
        ),
        (
            pick("cmd-shift-d", "ctrl-shift-d"),
            "composer.dictation",
            not_terminal,
        ),
        (pick("cmd-j", "ctrl-j"), "terminal.toggle", None),
        (pick("cmd-o", "ctrl-o"), "editor.openFavorite", None),
        (pick("cmd-d", "ctrl-d"), "terminal.split", terminal),
        (
            pick("cmd-shift-d", "ctrl-shift-d"),
            "terminal.splitVertical",
            terminal,
        ),
        (pick("cmd-n", "ctrl-n"), "terminal.new", terminal),
        (pick("cmd-w", "ctrl-w"), "terminal.close", terminal),
        (
            pick("cmd-shift-[", "ctrl-alt-["),
            "terminal.previous",
            terminal,
        ),
        (pick("cmd-shift-]", "ctrl-alt-]"), "terminal.next", terminal),
        (
            pick("cmd-shift-s", "ctrl-shift-s"),
            "thread.settle",
            not_terminal,
        ),
        (
            pick("cmd-shift-p", "ctrl-shift-p"),
            "thread.pin",
            not_terminal,
        ),
        (
            pick("cmd-shift-c", "ctrl-shift-c"),
            "thread.copyReference",
            not_terminal,
        ),
        (
            pick("cmd-z", "ctrl-z"),
            "thread.undo",
            Some("!Terminal && !Input"),
        ),
        ("c", "usage.cost", usage),
        ("t", "usage.tokens", usage),
        ("l", "usage.limits", usage),
        (pick("cmd-shift-1", "ctrl-!"), "usage.period.day", usage),
        (pick("cmd-shift-2", "ctrl-@"), "usage.period.week", usage),
        (pick("cmd-shift-3", "ctrl-#"), "usage.period.month", usage),
        (pick("cmd-shift-4", "ctrl-$"), "usage.period.quarter", usage),
        (
            pick("cmd-shift-m", "ctrl-shift-m"),
            "modelPicker.toggle",
            not_terminal,
        ),
        (
            pick("cmd-shift-h", "ctrl-shift-h"),
            "composer.host",
            not_terminal,
        ),
        (
            pick("cmd-shift-e", "ctrl-shift-e"),
            "composer.effort",
            not_terminal,
        ),
        (
            pick("cmd-shift-a", "ctrl-shift-a"),
            "composer.mode",
            not_terminal,
        ),
        (
            pick("cmd-shift-x", "ctrl-shift-x"),
            "composer.workspace",
            not_terminal,
        ),
        (
            pick("cmd-shift-g", "ctrl-shift-g"),
            "composer.branch",
            not_terminal,
        ),
        (
            pick("cmd-shift-l", "ctrl-shift-l"),
            "composer.previousWorktree",
            not_terminal,
        ),
        (pick("cmd-[", "ctrl-["), "navigation.back", not_terminal),
        (pick("cmd-]", "ctrl-]"), "navigation.forward", not_terminal),
        (pick("cmd-shift-[", "ctrl-{"), "thread.previous", None),
        (pick("cmd-shift-]", "ctrl-}"), "thread.next", None),
        (
            pick("cmd-alt-a", "ctrl-alt-a"),
            "theme.select",
            not_terminal,
        ),
        (
            pick("cmd-alt-shift-t", "ctrl-alt-shift-t"),
            "themeEditor.toggle",
            None,
        ),
        (
            pick("cmd-shift-k", "ctrl-shift-k"),
            "pullRequest.copyNumber",
            not_terminal,
        ),
        (
            pick("cmd-shift-up", "ctrl-shift-up"),
            "modelPicker.previousProvider",
            picker,
        ),
        (
            pick("cmd-shift-down", "ctrl-shift-down"),
            "modelPicker.nextProvider",
            picker,
        ),
        (pick("cmd-1", "ctrl-1"), "thread.jump.1", not_picker),
        (pick("cmd-1", "ctrl-1"), "modelPicker.jump.1", picker),
        (pick("cmd-2", "ctrl-2"), "thread.jump.2", not_picker),
        (pick("cmd-2", "ctrl-2"), "modelPicker.jump.2", picker),
        (pick("cmd-3", "ctrl-3"), "thread.jump.3", not_picker),
        (pick("cmd-3", "ctrl-3"), "modelPicker.jump.3", picker),
        (pick("cmd-4", "ctrl-4"), "thread.jump.4", not_picker),
        (pick("cmd-4", "ctrl-4"), "modelPicker.jump.4", picker),
        (pick("cmd-5", "ctrl-5"), "thread.jump.5", not_picker),
        (pick("cmd-5", "ctrl-5"), "modelPicker.jump.5", picker),
        (pick("cmd-6", "ctrl-6"), "thread.jump.6", not_picker),
        (pick("cmd-6", "ctrl-6"), "modelPicker.jump.6", picker),
        (pick("cmd-7", "ctrl-7"), "thread.jump.7", not_picker),
        (pick("cmd-7", "ctrl-7"), "modelPicker.jump.7", picker),
        (pick("cmd-8", "ctrl-8"), "thread.jump.8", not_picker),
        (pick("cmd-8", "ctrl-8"), "modelPicker.jump.8", picker),
        (pick("cmd-9", "ctrl-9"), "thread.jump.9", not_picker),
        (pick("cmd-9", "ctrl-9"), "modelPicker.jump.9", picker),
    ]
}

/// The app's version: the release's, or this source's in any other build.
pub const VERSION: &str = match option_env!("T3_RELEASE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

pub fn app_id() -> String {
    std::env::var("T3_DESKTOP_APP_ID").unwrap_or_else(|_| "t3code".into())
}

fn open_main_window(cx: &mut App) {
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("T3 Code".into()),
            ..Default::default()
        }),
        app_id: Some(app_id()),
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1200.), dp(800.)),
            cx,
        ))),
        ..Default::default()
    };
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| Workspace::new(window, cx))
    });
    cx.spawn(async move |cx| {
        let (window, workspace): (gpui_kit::AnyWindowHandle, gpui_kit::Entity<Workspace>) =
            opened.await?;
        cx.update(|cx| {
            activation::listen(window, workspace.read(cx).session.clone(), cx);
            app_update::answer(cx);
        });
        // Debug builds can be driven through `T3_DESKTOP_AUTOMATION` (see `automation.rs`).
        #[cfg(automation)]
        if let Ok(path) = std::env::var("T3_DESKTOP_AUTOMATION") {
            cx.update(|cx| automation::start(path, window, workspace.downgrade(), cx));
        }
        gpui_kit::Result::<()>::Ok(())
    })
    .detach_and_log_err(cx);
}

fn main() -> std::process::ExitCode {
    if std::env::args().nth(1).as_deref() == Some(preview::ARGUMENT) {
        return t3_preview::run(&assets::INTER);
    }
    let Some(_instance) = activation::claim() else {
        return std::process::ExitCode::SUCCESS;
    };
    frames::launched();
    gpui_kit::application()
        .with_assets(assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            assets::load_fonts(cx);
            dialog::init(cx);
            prefs::apply(cx);
            set_appearance_mode(
                match std::env::var("T3_DESKTOP_THEME").as_deref() {
                    Ok("light") => AppearanceMode::Light,
                    Ok("dark") => AppearanceMode::Dark,
                    // The Appearance page's choice, saved with this device's settings.
                    _ => match settings::store::client_value("theme", cx).as_str() {
                        Some("light") => AppearanceMode::Light,
                        Some("dark") => AppearanceMode::Dark,
                        _ => AppearanceMode::System,
                    },
                },
                cx,
            );
            let defaults: Vec<_> = default_bindings()
                .into_iter()
                .filter_map(|(keys, command, context)| {
                    keybindings::binding(keys, command, context, cx)
                })
                .collect();
            cx.bind_keys(defaults);
            // The desktop app menu's "Settings..." (`CmdOrCtrl+,`): not a keybindings.json
            // command, so the server's list never replaces it.
            cx.bind_keys([gpui_kit::KeyBinding::new(
                if cfg!(target_os = "macos") {
                    "cmd-,"
                } else {
                    "ctrl-,"
                },
                OpenSettings,
                None,
            )]);
            cx.on_action(|_: &CycleAppearance, cx| {
                let modes = AppearanceMode::ALL;
                let at = modes.iter().position(|mode| *mode == appearance_mode(cx));
                let next = modes[at.map_or(0, |at| (at + 1) % modes.len())];
                set_appearance_mode(next, cx);
                let branch = match next {
                    AppearanceMode::System => "system",
                    AppearanceMode::Light => "light",
                    AppearanceMode::Dark => "dark",
                };
                let said = i18n::choice("Appearance: Dark", branch);
                toast::show(
                    toast::Toast::new(toast::Kind::Plain, said)
                        .id("appearance-cycle")
                        .timeout(std::time::Duration::from_millis(1500)),
                    cx,
                );
            });
            local_server::start(cx);
            app_update::start(cx);
            cli_command::start(cx);
            local_server::quit_on_signals(cx);
            open_main_window(cx);
            cx.activate(true);
        });
    std::process::ExitCode::SUCCESS
}
