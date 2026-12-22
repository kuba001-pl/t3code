//! A side chat's tab (`SideThreadPane.tsx`): its title, Add to chat, delete and close over the
//! thread's own chat.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, FontWeight, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use t3_client::t3_protocol::common::ThreadId;

use crate::session::{RequestThreadExit, Session, ThreadExit};
use crate::settings::widgets::ghost_button;
use crate::thread_pane::ThreadPane;
use crate::ui::{theme, tip};

pub enum SideChatEvent {
    /// A reference to this side chat for the main thread's next message.
    AddToChat(String),
    Close,
}

pub struct SideChatPane {
    session: Entity<Session>,
    thread: ThreadId,
    pane: Entity<ThreadPane>,
}

impl EventEmitter<SideChatEvent> for SideChatPane {}

impl SideChatPane {
    pub fn new(
        session: Entity<Session>,
        thread: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pane = cx.new(|cx| ThreadPane::new(session.clone(), thread.clone(), window, cx));
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        Self {
            session,
            thread,
            pane,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.pane.update(cx, |pane, cx| pane.focus(window, cx));
    }
}

impl Render for SideChatPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let shell = &self.session.read(cx).shell;
        let thread = shell.threads.get(&self.thread);
        let synchronized = shell.synchronized;
        let listed = thread.is_some();
        let title = thread.map_or_else(|| "Side chat".to_owned(), |thread| thread.title.clone());
        // Closing an unused side chat deletes it, which would leave the link unreadable.
        let used = thread.is_some_and(|thread| {
            thread
                .extra
                .get("latestUserMessageAt")
                .is_some_and(serde_json::Value::is_string)
        });
        let reference = crate::mentions::thread_reference(&self.thread, &title);
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(px(36.))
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
                    Some("Add to chat".into()),
                    24.,
                    &theme,
                )
                .when(!used, |button| button.opacity(0.64))
                .tooltip(tip(if used {
                    "Adds this side chat to the main thread's next message."
                } else {
                    "Available after the first message."
                }))
                .when(used, |button| {
                    button.on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(SideChatEvent::AddToChat(reference.clone()));
                    }))
                }),
            )
            .child(
                ghost_button("side-chat-delete", Some("trash-2"), None, 24., &theme)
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
                ghost_button("side-chat-close", Some("x"), None, 24., &theme)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SideChatEvent::Close))),
            );
        let body = if listed {
            self.pane.clone().into_any_element()
        } else {
            div()
                .p_3()
                .text_xs()
                .line_height(px(16.))
                .text_color(theme.muted_foreground)
                .when(synchronized, |note| {
                    note.child("This side chat was deleted.")
                })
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
