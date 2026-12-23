//! A side chat's or a subagent's tab (`SideThreadPane.tsx`): its header over the thread's own chat.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Div, Entity, EventEmitter, FontWeight, IntoElement, ParentElement,
    Render, StatefulInteractiveElement, Styled, Window, div,
};
use t3_client::t3_protocol::common::ThreadId;

use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{RequestThreadExit, Session, ThreadExit};
use crate::settings::widgets::ghost_button;
use crate::subagents::logic::display_title;
use crate::subagents::{Header, Subagents};
use crate::theme::Theme;
use crate::thread_pane::ThreadPane;
use crate::ui::{Tipped, theme};

pub enum SideChatEvent {
    /// A reference to this side chat for the main thread's next message.
    AddToChat(String),
    Close,
    BackToSubagents,
    OpenInMainView,
}

pub struct SideChatPane {
    session: Entity<Session>,
    thread: ThreadId,
    pane: Entity<ThreadPane>,
    /// The parent's subagents, for a subagent's status.
    subagents: Option<Entity<Subagents>>,
}

impl EventEmitter<SideChatEvent> for SideChatPane {}

impl SideChatPane {
    pub fn new(
        session: Entity<Session>,
        thread: ThreadId,
        subagents: Option<Entity<Subagents>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pane = cx.new(|cx| ThreadPane::new(session.clone(), thread.clone(), window, cx));
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        if let Some(subagents) = &subagents {
            cx.observe(subagents, |_, _, cx| cx.notify()).detach();
        }
        Self {
            session,
            thread,
            pane,
            subagents,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.pane.update(cx, |pane, cx| pane.focus(window, cx));
    }

    /// `SubagentPaneHeader`.
    fn subagent_header(
        &self,
        subagents: &Entity<Subagents>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let thread = self.session.read(cx).shell.threads.get(&self.thread);
        let title = thread.map_or_else(|| t("Subagent").to_owned(), |t| display_title(&t.title));
        let listed = thread.is_some();
        let Header { glyph, line, stop } =
            subagents.update(cx, |list, cx| list.header(&self.thread, theme, cx));
        let button = |id: &'static str, glyph| ghost_button(id, Some(glyph), None, 24., theme);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(6.))
            .h(dp(36.))
            .pl_2()
            .pr(dp(6.))
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                button("subagent-back", "arrow-left")
                    .tip(t("Back to subagents"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SideChatEvent::BackToSubagents))),
            )
            .child(glyph)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(title),
            )
            .when(listed, |header| header.child(line).children(stop))
            .when(listed, |header| {
                header.child(
                    button("subagent-main", "arrow-up-right")
                        .tip(t("Open in main view"))
                        .on_click(
                            cx.listener(|_, _, _, cx| cx.emit(SideChatEvent::OpenInMainView)),
                        ),
                )
            })
            .child(
                button("subagent-close", "x")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SideChatEvent::Close))),
            )
    }

    fn side_chat_header(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let thread = self.session.read(cx).shell.threads.get(&self.thread);
        let listed = thread.is_some();
        let title = thread.map_or_else(|| t("Side chat").to_owned(), |thread| thread.title.clone());
        // Closing an unused side chat deletes it, which would leave the link unreadable.
        let used = thread.is_some_and(|thread| {
            thread
                .extra
                .get("latestUserMessageAt")
                .is_some_and(serde_json::Value::is_string)
        });
        let reference = crate::mentions::thread_reference(&self.thread, &title);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(dp(36.))
            .pl_3()
            .pr_1()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(title),
            )
            .child(
                ghost_button(
                    "side-chat-add",
                    None,
                    Some(t("Add to chat").into()),
                    24.,
                    theme,
                )
                .when(!used, |button| button.opacity(0.64))
                .tip(if used {
                    t("Adds this side chat to the main thread's next message.")
                } else {
                    t("Available after the first message.")
                })
                .when(used, |button| {
                    button.on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SideChatEvent::AddToChat(reference.clone()));
                    }))
                }),
            )
            .child(
                ghost_button("side-chat-delete", Some("trash-2"), None, 24., theme)
                    .when(!listed, |button| button.opacity(0.64))
                    .when(listed, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| {
                            let thread = this.thread.clone();
                            this.session.update(cx, |_, cx| {
                                cx.emit(RequestThreadExit::one(ThreadExit::Delete, thread));
                            });
                        }))
                    }),
            )
            .child(
                ghost_button("side-chat-close", Some("x"), None, 24., theme)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SideChatEvent::Close))),
            )
    }
}

impl Render for SideChatPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let session = self.session.read(cx);
        let listed = session.shell.threads.contains_key(&self.thread);
        let synchronized = !session.is_loading();
        let missing = if self.subagents.is_some() {
            t("This thread is no longer available.")
        } else {
            t("This side chat was deleted.")
        };
        let header = match &self.subagents {
            Some(subagents) => self.subagent_header(subagents, &theme, cx),
            None => self.side_chat_header(&theme, cx),
        };
        let body = if listed {
            self.pane.clone().into_any_element()
        } else {
            div()
                .p_3()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .when(synchronized, |note| note.child(missing))
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(header)
            .child(div().flex().flex_col().flex_1().min_h_0().child(body))
    }
}
