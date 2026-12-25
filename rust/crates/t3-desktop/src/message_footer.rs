//! The row under a message that shows while the pointer is on it: when it was sent, and what can
//! be done with it (`AssistantMessageMeta`, `messageActions`).

use std::time::Duration;

use gpui_kit::{
    App, ClipboardItem, ElementId, Entity, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder as _,
};
use t3_client::t3_protocol::thread::{ItemStatus, TurnItem, TurnItemBody};

use crate::i18n::t;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::reply::ReplyRequested;
use crate::session::Session;
use crate::session::rewind::Target;
use crate::theme::{Theme, radius};
use crate::time;
use crate::ui::{Tipped, icon, theme};

/// The group a message row and its footer share.
pub const GROUP: &str = "message";

const COPIED_FOR: Duration = Duration::from_millis(1200);
const LINK_MAX_CHARS: usize = 8_000;

fn action(id: ElementId, glyph: &'static str, theme: &Theme) -> Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(24.))
        .rounded(radius())
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(icon(
            glyph,
            dp(12.),
            if glyph == "check" {
                theme.primary
            } else {
                theme.muted_foreground
            },
        ))
}

/// `MessageCopyButton variant="ghost"`.
#[derive(IntoElement)]
struct CopyAction {
    id: ElementId,
    glyph: &'static str,
    label: &'static str,
    text: String,
}

impl RenderOnce for CopyAction {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let copied = window.use_keyed_state(self.id.clone(), cx, |_, _| false);
        let done = *copied.read(cx);
        let glyph = if done { "check" } else { self.glyph };
        action(self.id, glyph, theme(cx))
            .tip(self.label)
            .when(!done, |button| {
                button.on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(self.text.clone()));
                    copied.update(cx, |copied, cx| {
                        *copied = true;
                        cx.notify();
                    });
                    let copied = copied.downgrade();
                    cx.spawn(async move |cx| {
                        cx.background_executor().timer(COPIED_FOR).await;
                        let _ = copied.update(cx, |copied, cx| {
                            *copied = false;
                            cx.notify();
                        });
                    })
                    .detach();
                })
            })
    }
}

pub fn sent_at(iso: &str, theme: &Theme) -> Stateful<gpui_kit::Div> {
    crate::prefs::tabular(div())
        .id(SharedString::from(format!("sent-at/{iso}")))
        .flex_none()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(time::day_clock(iso))
        .tip(time::full(iso))
}

/// `promptLinkFor`: a link that opens a new thread with this prompt.
pub fn prompt_link(prompt: &str, context: &[(&str, String)]) -> Option<String> {
    let prompt = prompt.trim();
    if prompt.is_empty() || prompt.encode_utf16().count() > LINK_MAX_CHARS {
        return None;
    }
    let mut link = url::Url::parse("https://app.t3.codes/new").ok()?;
    link.query_pairs_mut()
        .append_pair("prompt", prompt)
        .extend_pairs(context);
    Some(link.into())
}

/// The footer with a link before its time, which shows with it.
pub fn led_by(link: Option<gpui_kit::AnyElement>, footer: gpui_kit::Div) -> gpui_kit::Div {
    let link = link.map(|link| {
        div()
            .opacity(0.)
            .group_hover(GROUP, |style| style.opacity(1.))
            .child(link)
    });
    let line = div().flex().items_center().gap_2();
    line.children(link).child(footer)
}

/// `rewind` goes back to before the message, where the thread can.
pub fn user(
    item: &TurnItem,
    text: &str,
    rewind: Option<Target>,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> gpui_kit::Div {
    let id = |name: &str| ElementId::Name(format!("{name}:{}", item.base.id).into());
    let text = crate::chips::with_labels(text);
    let link = prompt_link(&text, &[]);
    div()
        .flex()
        .h(dp(24.))
        .items_center()
        .gap_2()
        .opacity(0.)
        .group_hover(GROUP, |style| style.opacity(1.))
        .child(sent_at(&item.base.updated_at, theme))
        .child(
            div()
                .flex()
                .gap(dp(2.))
                .children(rewind.map(|target| {
                    let state = session.read(cx);
                    let busy = state.rewinding.is_some()
                        || state.grants.deny("orchestration:operate")
                        || (state.thread.read(cx).detail.as_ref())
                            .is_some_and(|detail| detail.activity_run().is_some());
                    let session = session.clone();
                    let edit = action(id("edit"), "pencil", theme).tip(t("Edit from here"));
                    if busy {
                        edit.opacity(0.64).cursor_default()
                    } else {
                        edit.on_click(move |_, _, cx| {
                            session.update(cx, |session, cx| {
                                session.ask_rewind(target.clone(), cx);
                            });
                        })
                    }
                }))
                .when(!text.trim().is_empty(), |actions| {
                    actions.child(CopyAction {
                        id: id("copy"),
                        glyph: "copy",
                        label: t("Copy message"),
                        text,
                    })
                })
                .children(link.map(|text| CopyAction {
                    id: id("copy-link"),
                    glyph: "link",
                    label: t("Copy prompt link"),
                    text,
                })),
        )
}

pub fn assistant(
    item: &TurnItem,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> gpui_kit::Div {
    let TurnItemBody::AssistantMessage { text, .. } = &item.body else {
        return div();
    };
    let id = |name: &str| ElementId::Name(format!("{name}:{}", item.base.id).into());
    let completed = item.base.status == ItemStatus::Completed;
    // A thread beside something else has no place to open the fork in.
    let fork = item
        .base
        .run_id
        .clone()
        .filter(|_| completed && !session.read(cx).is_hosted());
    div()
        .flex()
        .h(dp(24.))
        .items_center()
        .gap_2()
        .when(!completed, |row| row.child(status_badge(item, theme)))
        .when(!text.trim().is_empty(), |row| {
            row.child(CopyAction {
                id: id("copy"),
                glyph: "copy",
                label: t("Copy message"),
                text: crate::codex_directives::for_copy(&text).into_owned(),
            })
        })
        .children(fork.map(|run| {
            let session = session.clone();
            let thread = item.base.thread_id.clone();
            action(id("fork"), "git-fork", theme)
                .tip(t("Fork from this response"))
                .on_click(move |_, _, cx| {
                    session.update(cx, |session, cx| {
                        session.fork_from_run(thread.clone(), run.clone(), cx);
                    });
                })
        }))
        .when(
            item.base.status != ItemStatus::Running && !text.trim().is_empty(),
            |row| {
                let (session, item) = (session.clone(), item.clone());
                row.child(
                    action(id("reply"), "reply", theme)
                        .tip(t("Reply to this response"))
                        .on_click(move |_, _, cx| {
                            let record = crate::reply::record(&item, session.read(cx), cx);
                            if let Some(record) = record {
                                session.update(cx, |_, cx| cx.emit(ReplyRequested(record)));
                            }
                        }),
                )
            },
        )
        .children(
            (item.base.status != ItemStatus::Running && !text.trim().is_empty())
                .then(|| {
                    let machine = session.read(cx).current;
                    let id =
                        crate::read_aloud::reply_id(machine, &item.base.thread_id, &item.base.id);
                    crate::read_aloud::button(id, text, theme, cx)
                })
                .flatten(),
        )
        .child(sent_at(&item.base.updated_at, theme))
}

fn status_badge(item: &TurnItem, theme: &Theme) -> gpui_kit::Div {
    let status = serde_json::to_value(item.base.status)
        .ok()
        .and_then(|status| status.as_str().map(str::to_owned))
        .unwrap_or_default();
    div()
        .flex_none()
        .rounded_full()
        .border_1()
        .border_color(theme.border.opacity(0.7))
        .px(dp(6.))
        .py(dp(2.))
        .font_family(mono_font())
        .text_size(dp(10.))
        .line_height(dp(14.))
        .text_color(theme.muted_foreground)
        .child(SharedString::from(status))
}
