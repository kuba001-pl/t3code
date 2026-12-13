//! T3 Code native desktop client.

mod assets;
#[cfg(debug_assertions)]
mod automation;
mod branch_toolbar;
mod bridge;
mod composer;
mod credentials;
mod device_frame;
mod device_panel;
mod device_stream;
mod device_video;
mod dialog;
mod file_icons;
mod mentions;
mod model_name;
mod project_icon;
mod session;
mod sidebar;
mod terminal;
mod theme;
mod thread_view;
mod time;
mod timeline;
mod ui;
mod workspace;

use gpui_kit::{
    App, AppContext, Bounds, TaskExt, TitlebarOptions, WindowAppearance, WindowBounds,
    WindowOptions, actions, px, size,
};
use theme::{Appearance, Theme};
use workspace::Workspace;

actions!(t3, [ToggleAppearance, ToggleSidebar, ToggleRightPanel]);

pub fn set_appearance(appearance: Appearance, cx: &mut App) {
    let theme = Theme::new(appearance);
    theme.apply_to_components(cx);
    cx.set_global(theme);
    cx.refresh_windows();
}

fn system_appearance(cx: &App) -> Appearance {
    match std::env::var("T3_DESKTOP_THEME").as_deref() {
        Ok("light") => return Appearance::Light,
        Ok("dark") => return Appearance::Dark,
        _ => {}
    }
    match cx.window_appearance() {
        WindowAppearance::Light | WindowAppearance::VibrantLight => Appearance::Light,
        WindowAppearance::Dark | WindowAppearance::VibrantDark => Appearance::Dark,
    }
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
    #[cfg(debug_assertions)]
    cx.spawn(async move |cx| {
        let (window, workspace): (gpui_kit::AnyWindowHandle, gpui_kit::Entity<Workspace>) =
            opened.await?;
        if let Ok(path) = std::env::var("T3_DESKTOP_AUTOMATION") {
            cx.update(|cx| automation::start(path, window, workspace.downgrade(), cx));
        }
        gpui_kit::Result::<()>::Ok(())
    })
    .detach_and_log_err(cx);
    #[cfg(not(debug_assertions))]
    opened.detach_and_log_err(cx);
}

fn main() {
    gpui_kit::application()
        .with_assets(assets::Assets)
        .run(|cx| {
            gpui_kit::init(cx);
            assets::load_fonts(cx);
            set_appearance(system_appearance(cx), cx);
            terminal::drawer::bind_keys(cx);
            cx.on_action(|_: &ToggleAppearance, cx| {
                let next = if cx.global::<Theme>().is_dark() {
                    Appearance::Light
                } else {
                    Appearance::Dark
                };
                set_appearance(next, cx);
            });
            open_main_window(cx);
            cx.activate(true);
        });
}
