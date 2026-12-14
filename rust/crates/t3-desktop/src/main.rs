//! T3 Code native desktop client.

mod activity;
mod assets;
#[cfg(automation)]
mod automation;
mod branch_toolbar;
mod bridge;
mod code_block;
mod composer;
mod credentials;
mod device_frame;
mod device_panel;
mod device_stream;
mod device_video;
mod dialog;
mod file_icons;
mod file_link;
mod frames;
mod mentions;
mod model_name;
mod palette;
mod project_icon;
mod session;
mod sidebar;
mod terminal;
mod theme;
mod thread_view;
mod time;
mod timeline;
mod toast;
mod ui;
mod workspace;

use gpui_kit::{
    App, AppContext, Bounds, KeyBinding, TaskExt, TitlebarOptions, WindowAppearance, WindowBounds,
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
        TogglePalette,
        NewLocalThread
    ]
);

pub fn set_appearance(appearance: Appearance, cx: &mut App) {
    let theme = Theme::new(appearance);
    theme.apply_to_components(cx);
    cx.set_global(theme);
    cx.refresh_windows();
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
/// has; `!terminalFocus` is the `Terminal` key context.
fn bind_keys(cx: &mut App) {
    let mac = cfg!(target_os = "macos");
    let pick = |mac_key: &'static str, other: &'static str| if mac { mac_key } else { other };
    cx.bind_keys([
        KeyBinding::new(pick("cmd-b", "ctrl-b"), ToggleSidebar, None),
        KeyBinding::new(pick("cmd-alt-b", "ctrl-alt-b"), ToggleRightPanel, None),
        KeyBinding::new(pick("cmd-k", "ctrl-k"), TogglePalette, Some("!Terminal")),
        KeyBinding::new(
            pick("cmd-shift-n", "ctrl-shift-n"),
            NewLocalThread,
            Some("!Terminal"),
        ),
        KeyBinding::new(
            pick("cmd-alt-shift-a", "ctrl-alt-shift-a"),
            CycleAppearance,
            Some("!Terminal"),
        ),
    ]);
}

fn open_main_window(cx: &mut App) {
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("T3 Code".into()),
            ..Default::default()
        }),
        app_id: Some(std::env::var("T3_DESKTOP_APP_ID").unwrap_or_else(|_| "t3code".into())),
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1200.), px(800.)),
            cx,
        ))),
        ..Default::default()
    };
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| Workspace::new(window, cx))
    });
    // Debug builds can be driven through `T3_DESKTOP_AUTOMATION` (see `automation.rs`).
    #[cfg(automation)]
    cx.spawn(async move |cx| {
        let (window, workspace): (gpui_kit::AnyWindowHandle, gpui_kit::Entity<Workspace>) =
            opened.await?;
        if let Ok(path) = std::env::var("T3_DESKTOP_AUTOMATION") {
            cx.update(|cx| automation::start(path, window, workspace.downgrade(), cx));
        }
        gpui_kit::Result::<()>::Ok(())
    })
    .detach_and_log_err(cx);
    #[cfg(not(automation))]
    opened.detach_and_log_err(cx);
}

fn main() {
    gpui_kit::application()
        .with_assets(assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            assets::load_fonts(cx);
            set_appearance_mode(
                match std::env::var("T3_DESKTOP_THEME").as_deref() {
                    Ok("light") => AppearanceMode::Light,
                    Ok("dark") => AppearanceMode::Dark,
                    _ => AppearanceMode::System,
                },
                cx,
            );
            terminal::drawer::bind_keys(cx);
            bind_keys(cx);
            cx.on_action(|_: &CycleAppearance, cx| {
                let modes = AppearanceMode::ALL;
                let at = modes.iter().position(|mode| *mode == appearance_mode(cx));
                let next = modes[at.map_or(0, |at| (at + 1) % modes.len())];
                set_appearance_mode(next, cx);
                toast::show(
                    toast::Toast::new(toast::Kind::Plain, format!("Appearance: {}", next.label()))
                        .id("appearance-cycle")
                        .timeout(std::time::Duration::from_millis(1500)),
                    cx,
                );
            });
            open_main_window(cx);
            cx.activate(true);
        });
}
