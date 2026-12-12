//! T3 Code native desktop client.

mod theme;

use gpui_kit::{
    App, AppContext, Bounds, Context, IntoElement, ParentElement, Render, Styled, TaskExt,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, px, size,
};
use theme::Theme;

struct AppShell {
    theme: Theme,
}

impl Render for AppShell {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        div()
            .flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .w(theme.sidebar_width)
                    .h_full()
                    .p_3()
                    .gap_2()
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(theme.border)
                    .child(div().text_sm().child("T3 Code"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("No projects yet"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .text_color(theme.muted_foreground)
                    .child("Select a thread to get started"),
            )
    }
}

fn open_main_window(cx: &mut App) {
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("T3 Code".into()),
            ..Default::default()
        }),
        app_id: Some("t3code".into()),
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1200.), px(800.)),
            cx,
        ))),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, |_, cx| {
        cx.new(|_| AppShell {
            theme: Theme::dark(),
        })
    })
    .detach_and_log_err(cx);
}

fn main() {
    gpui_kit::application().run(|cx| {
        gpui_kit::init(cx);
        open_main_window(cx);
        cx.activate(true);
    });
}
