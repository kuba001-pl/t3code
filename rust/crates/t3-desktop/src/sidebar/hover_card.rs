//! The card beside a sidebar row under the pointer (`SidebarThreadTooltip`), with the shared
//! tooltip's timing: it opens after a rest, and at once when moving on from another row's card.

use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, IntoElement, ParentElement, Styled, Task, anchored,
    deferred, div, px, relative,
};
use serde_json::Value;
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use super::Sidebar;
use crate::project_icon::project_icon;
use crate::session::Session;
use crate::theme::Theme;
use crate::ui::{icon, popup, provider_icon, theme};

const OPEN_DELAY: Duration = Duration::from_millis(600);
const REOPEN_WINDOW: Duration = Duration::from_millis(400);

#[derive(Default)]
pub(super) struct HoverCard {
    thread: Option<ThreadId>,
    opening: Option<Task<()>>,
    closed_at: Option<Instant>,
}

impl Sidebar {
    pub(super) fn rest_on_row(&mut self, thread: &ThreadId, cx: &mut Context<Self>) {
        let card = &mut self.hover_card;
        if card.thread.is_some()
            || card
                .closed_at
                .is_some_and(|at| at.elapsed() < REOPEN_WINDOW)
        {
            card.thread = Some(thread.clone());
            return;
        }
        let thread = thread.clone();
        card.opening = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(OPEN_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.hover_card.thread = Some(thread);
                cx.notify();
            });
        }));
    }

    /// The pointer left the row, or pressed it.
    pub(super) fn hide_card(&mut self) {
        self.hover_card.opening = None;
        if self.hover_card.thread.take().is_some() {
            self.hover_card.closed_at = Some(Instant::now());
        }
    }

    pub(super) fn row_card(&self, thread: &ThreadShell, cx: &Context<Self>) -> Option<AnyElement> {
        if self.hover_card.thread.as_ref() != Some(&thread.id) || self.row_menu.is_some() {
            return None;
        }
        let theme = theme(cx);
        let card = card(self.session.read(cx), thread, theme);
        Some(
            div()
                .absolute()
                .top_0()
                .left(relative(1.))
                .ml(px(-4.))
                .child(deferred(
                    anchored().snap_to_window_with_margin(px(4.)).child(card),
                ))
                .into_any_element(),
        )
    }
}

fn line(mark: impl IntoElement, text: impl Into<gpui_kit::SharedString>, ink: Hsla) -> AnyElement {
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_2()
        .child(mark)
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(ink)
                .child(text.into()),
        )
        .into_any_element()
}

fn card(session: &Session, thread: &ThreadShell, theme: &Theme) -> AnyElement {
    let ink = theme.foreground.opacity(0.75);
    let muted = theme.muted_foreground;
    let glyph = |name: &str| icon(name, px(12.), muted);
    let project = session
        .shell
        .projects
        .iter()
        .find(|project| project.id == thread.project_id);
    let provider = |id: &str| session.providers.iter().find(|p| p.instance_id == id);
    let selection = &thread.model_selection;
    let model = provider(&selection.instance_id)
        .and_then(|provider| {
            provider
                .models
                .iter()
                .find(|model| model.slug == selection.model)
        })
        .map_or_else(|| selection.model.clone(), |model| model.name.clone());
    let handed_off: Vec<String> = thread
        .extra
        .get("providerInstanceHistory")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| *id != selection.instance_id)
        .map(|id| {
            provider(id)
                .and_then(|provider| provider.display_name.clone())
                .unwrap_or_else(|| id.to_owned())
        })
        .collect();
    let error = thread
        .extra
        .get("lastError")
        .is_some_and(Value::is_string)
        .then(|| {
            if thread.extra.get("lastErrorClass").and_then(Value::as_str) == Some("usage_limit") {
                ("Usage limit reached", theme.warning)
            } else {
                ("Error occurred", theme.destructive)
            }
        });
    let title = if thread.title.trim().is_empty() {
        "New thread".to_owned()
    } else {
        thread.title.clone()
    };
    popup(theme)
        .max_w(px(320.))
        .px_3()
        .py_3()
        .flex()
        .flex_col()
        .gap_2()
        .text_xs()
        .line_height(px(16.))
        .child(
            div()
                .min_w_0()
                .truncate()
                .line_height(px(15.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .pl(px(2.))
                .text_color(muted)
                .when_some(project, |lines, project| {
                    let mark = project_icon(Some(project), &project.title, px(12.), theme);
                    lines.child(line(mark, project.title.clone(), ink))
                })
                .when_some(session.environment_label.clone(), |lines, label| {
                    lines.child(line(glyph("monitor"), label, ink))
                })
                .when_some(thread.branch.clone(), |lines, branch| {
                    lines.child(line(glyph("git-branch"), branch, muted))
                })
                .when_some(thread.worktree_path.as_deref(), |lines, path| {
                    // `formatWorktreePathForDisplay`: the folder's name.
                    let name = path.trim_end_matches('/').rsplit('/').next();
                    lines.child(line(
                        glyph("folder-git-2"),
                        name.unwrap_or(path).to_owned(),
                        muted,
                    ))
                })
                .child(line(
                    div().opacity(0.6).child(provider_icon(
                        &thread.provider_instance_id,
                        session,
                        px(12.),
                        theme,
                    )),
                    model,
                    ink,
                ))
                .when(!handed_off.is_empty(), |lines| {
                    lines.child(line(
                        glyph("arrow-right-left"),
                        format!("Handed off from {}", handed_off.join(", ")),
                        ink,
                    ))
                })
                .when_some(error, |lines, (text, tone)| {
                    lines.child(line(icon("circle-alert", px(12.), tone), text, tone))
                }),
        )
        .into_any_element()
}
