//! The window's root: the pairing screen until a server is connected, then sidebar + thread.

use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyView, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, StyleRefinement, Styled,
    Window, div, px, svg,
};

use crate::assets::UI_FONT;
use crate::composer::Composer;
use crate::device_panel::DevicePanel;
use crate::session::{Connection, Session};
use crate::sidebar::Sidebar;
use crate::theme::{RADIUS, RADIUS_2XL, RADIUS_XL, SIDEBAR_WIDTH};
use crate::thread_view::ThreadView;
use crate::ui::{ButtonKind, button, icon, theme};
use crate::{ToggleRightPanel, ToggleSidebar};

pub struct Workspace {
    pub session: Entity<Session>,
    /// Driven by the debug automation hook.
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub composer: Entity<Composer>,
    sidebar: AnyView,
    thread_view: AnyView,
    thread_view_entity: Entity<ThreadView>,
    pub server_input: Entity<InputState>,
    pub pairing_input: Entity<InputState>,
    pub sidebar_open: bool,
    pub device_panel: Entity<DevicePanel>,
    pub right_panel_open: bool,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let session = cx.new(Session::new);
        let composer = cx.new(|cx| Composer::new(session.clone(), window, cx));
        let sidebar = cx.new(|cx| Sidebar::new(session.clone(), window, cx));
        let thread_view = cx.new(|cx| ThreadView::new(session.clone(), composer.clone(), cx));
        let device_panel = cx.new(|cx| DevicePanel::new(session.clone(), cx));
        let server_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("http://127.0.0.1:3773"));
        let pairing_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Paste a one-time token or pairing secret")
        });
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        Self {
            session,
            composer,
            sidebar: AnyView::from(sidebar),
            thread_view: AnyView::from(thread_view.clone()),
            thread_view_entity: thread_view,
            server_input,
            pairing_input,
            sidebar_open: true,
            device_panel,
            right_panel_open: false,
        }
    }

    /// The header's right-panel toggle.
    pub fn toggle_right_panel(&mut self, cx: &mut Context<Self>) {
        self.right_panel_open = !self.right_panel_open;
        let open = self.right_panel_open;
        self.device_panel
            .update(cx, |panel, cx| panel.set_visible(open, cx));
        cx.notify();
    }

    pub fn pair(&mut self, cx: &mut Context<Self>) {
        let url = self.server_input.read(cx).value().to_string();
        let pairing = self.pairing_input.read(cx).value().to_string();
        self.session
            .update(cx, |session, cx| session.pair(url, pairing, cx));
    }

    /// Modeled on the web app's pairing page (`/pair`): the same card, copy and controls, plus
    /// the server URL a native client needs (a pairing link fills it in).
    fn pairing_screen(
        &self,
        error: Option<SharedString>,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = theme(cx).clone();
        let field = |label: &'static str, input: &Entity<InputState>| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(label),
                )
                .child(Input::new(input))
        };
        div()
            .flex()
            .size_full()
            .items_center()
            .justify_center()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(576.))
                    .p_6()
                    .rounded(RADIUS_2XL)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.card)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_lg()
                            .font_weight(FontWeight::MEDIUM)
                            .child(
                                svg()
                                    .path("icons/t3-wordmark.svg")
                                    .w(px(21.))
                                    .h(px(12.6))
                                    .text_color(theme.foreground),
                            )
                            .child(div().text_color(theme.muted_foreground).child("Code")),
                    )
                    .child(
                        div()
                            .mt_6()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Pair with this environment"),
                    )
                    .child(
                        div()
                            .mt_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(
                                "Enter a pairing token to start a session with this environment.",
                            ),
                    )
                    .child(div().mt_6().child(field("Server URL", &self.server_input)))
                    .child(
                        div()
                            .mt_4()
                            .child(field("Pairing token", &self.pairing_input)),
                    )
                    .children(error.map(|error| {
                        div()
                            .mt_4()
                            .px_3()
                            .py_2()
                            .rounded(RADIUS)
                            .bg(theme.destructive.opacity(0.12))
                            .text_xs()
                            .text_color(theme.error_foreground)
                            .child(error)
                    }))
                    .child(
                        div()
                            .mt_4()
                            .flex()
                            .gap_2()
                            .child(
                                button(
                                    "pair",
                                    if busy { "Pairing…" } else { "Continue" },
                                    ButtonKind::Primary,
                                    &theme,
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.pair(cx))),
                            )
                            .child(
                                button("reload", "Reload app", ButtonKind::Outline, &theme)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.session.update(cx, Session::retry);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .mt_6()
                            .p_3()
                            .rounded(RADIUS_XL)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .line_height(px(20.))
                            .text_color(theme.muted_foreground)
                            .child(
                                "This environment accepts one-time pairing tokens. Pairing links \
                                 fill in the server URL, or you can paste the token here.",
                            ),
                    ),
            )
    }

    fn failed_screen(
        &self,
        message: SharedString,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = theme(cx).clone();
        div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(icon("unplug", px(20.), theme.muted_foreground))
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Can't reach the server"),
            )
            .child(
                div()
                    .max_w(px(420.))
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(message),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("forget", "Pair again", ButtonKind::Outline, &theme).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.session.update(cx, Session::sign_out);
                            }),
                        ),
                    )
                    .child(
                        button("retry", "Retry", ButtonKind::Primary, &theme).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.session.update(cx, Session::retry);
                            }),
                        ),
                    ),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connection = self.session.read(cx).connection.clone();
        let theme = theme(cx).clone();
        let root = div()
            .id("workspace")
            .size_full()
            .bg(theme.background)
            .font_family(UI_FONT)
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.sidebar_open = !this.sidebar_open;
                let open = this.sidebar_open;
                this.thread_view_entity.update(cx, |view, cx| {
                    view.sidebar_open = open;
                    cx.notify();
                });
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleRightPanel, _, cx| {
                this.toggle_right_panel(cx);
            }));
        match connection {
            Connection::Pairing { error, busy } => root.child(self.pairing_screen(error, busy, cx)),
            Connection::Failed(message) if self.session.read(cx).client().is_none() => {
                root.child(self.failed_screen(message, cx))
            }
            Connection::Connecting if self.session.read(cx).client().is_none() => root.child(
                div()
                    .flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Connecting…"),
            ),
            _ => root.child(
                div()
                    .flex()
                    .size_full()
                    // Cached: a streamed token repaints the timeline, not the sidebar.
                    .when(self.sidebar_open, |row| {
                        row.child(
                            self.sidebar.clone().cached(
                                StyleRefinement::default()
                                    .w(SIDEBAR_WIDTH)
                                    .h_full()
                                    .flex_none(),
                            ),
                        )
                    })
                    .child(
                        self.thread_view
                            .clone()
                            .cached(StyleRefinement::default().flex_1().h_full().min_w_0()),
                    )
                    .when(self.right_panel_open, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .w(gpui_kit::relative(0.4))
                                .min_w(px(360.))
                                .h_full()
                                .border_l_1()
                                .border_color(theme.border)
                                .child(self.device_panel.clone()),
                        )
                    }),
            ),
        }
    }
}
