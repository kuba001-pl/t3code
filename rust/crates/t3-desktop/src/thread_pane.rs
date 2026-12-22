//! One thread beside something else (`WorkflowThreadPane.tsx`): the same chat as anywhere,
//! composer included, without its header.

use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div, px,
};
use t3_client::t3_protocol::common::ThreadId;

use crate::composer::Composer;
use crate::session::Session;
use crate::thread_view::ThreadView;
use crate::ui::theme;

pub struct ThreadPane {
    session: Entity<Session>,
    thread: ThreadId,
    composer: Entity<Composer>,
    view: Entity<ThreadView>,
}

impl ThreadPane {
    pub fn new(
        host: Entity<Session>,
        thread: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session = cx.new(|cx| Session::hosted(host, thread.clone(), cx));
        let composer = cx.new(|cx| Composer::new(session.clone(), window, cx));
        let view = cx.new(|cx| {
            let mut view = ThreadView::new(session.clone(), composer.clone(), cx);
            view.embedded = true;
            view
        });
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        Self {
            session,
            thread,
            composer,
            view,
        }
    }

    /// Whether the keyboard is typing into this chat.
    pub fn is_typing(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.composer.read(cx).is_focused(window, cx)
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |composer, cx| composer.focus(window, cx));
    }
}

impl Render for ThreadPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let session = self.session.read(cx);
        let missing = !session.shell.threads.contains_key(&self.thread);
        let pane = div().flex().flex_col().size_full().min_h_0();
        if missing {
            return pane.child(
                div()
                    .p_3()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(theme(cx).muted_foreground)
                    .child(if !session.is_loading() {
                        "This thread is no longer there."
                    } else {
                        "Loading the thread…"
                    }),
            );
        }
        pane.child(self.view.clone())
    }
}
