//! The card beside a sidebar row under the pointer (`SidebarThreadTooltip`), with the shared
//! tooltip's timing: it opens after a rest, and at once when moving on from another row's card.

use std::time::{Duration, Instant};

use gpui_kit::{
    AnyElement, Context, Hsla, IntoElement, ParentElement, Styled, Task, anchored, deferred, div,
    relative,
};
use serde_json::Value;
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use super::Sidebar;
use crate::i18n::t;
use crate::prefs::dp;
use crate::project_icon::project_icon;
use crate::session::Session;
use crate::theme::Theme;
use crate::ui::{icon, provider_icon, theme, thread_card, thread_card_line};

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
        let card = card(self, self.session.read(cx), thread, theme);
        Some(
            div()
                .absolute()
                .top_0()
                .left(relative(1.))
                .ml(dp(-4.))
                .child(deferred(
                    anchored().snap_to_window_with_margin(dp(4.)).child(card),
                ))
                .into_any_element(),
        )
    }
}

fn line(mark: impl IntoElement, text: impl Into<gpui_kit::SharedString>, ink: Hsla) -> AnyElement {
    thread_card_line(mark, text.into())
        .text_color(ink)
        .into_any_element()
}

fn card(sidebar: &Sidebar, session: &Session, thread: &ThreadShell, theme: &Theme) -> AnyElement {
    let ink = theme.foreground.opacity(0.75);
    let muted = theme.muted_foreground;
    let glyph = |name: &str| icon(name, dp(12.), muted);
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
                (t("Usage limit reached"), theme.warning)
            } else {
                (t("Error occurred"), theme.destructive)
            }
        });
    let title = if thread.title.trim().is_empty() {
        t("New thread").to_owned()
    } else {
        thread.title.clone()
    };
    let mut lines = Vec::new();
    if let Some(project) = project {
        let mark = project_icon(Some(project), &project.title, dp(12.), theme);
        lines.push(line(mark, sidebar.project_name(project).to_owned(), ink));
    }
    let machine = session.machine(thread.server);
    lines.push(line(
        glyph(machine.icon()),
        machine.environment_label().to_owned(),
        ink,
    ));
    if let Some(branch) = thread.branch.clone() {
        lines.push(line(glyph("git-branch"), branch, muted));
    }
    if let Some(path) = thread.worktree_path.as_deref() {
        // `formatWorktreePathForDisplay`: the folder's name.
        let name = path.trim_end_matches('/').rsplit('/').next();
        let name = name.unwrap_or(path).to_owned();
        lines.push(line(glyph("folder-git-2"), name, muted));
    }
    if let Some(note) = super::pressure::note(machine, &thread.id) {
        lines.push(
            div()
                .flex()
                .min_w_0()
                .items_start()
                .gap_2()
                .text_color(theme.warning)
                .child(
                    icon("triangle-alert", dp(12.), theme.warning)
                        .flex_none()
                        .mt(dp(2.)),
                )
                .child(div().flex_1().min_w_0().child(note))
                .into_any_element(),
        );
    }
    let mark = provider_icon(&thread.provider_instance_id, machine, dp(12.), theme);
    let model = match crate::ui::account_name(machine, &thread.provider_instance_id) {
        Some(account) => format!("{model} · {account}"),
        None => model,
    };
    lines.push(line(div().opacity(0.6).child(mark), model, ink));
    if !handed_off.is_empty() {
        let text = tr!("Handed off from {}", _ = handed_off.join(", "));
        lines.push(line(glyph("arrow-right-left"), text, ink));
    }
    if let Some((text, tone)) = error {
        lines.push(line(icon("circle-alert", dp(12.), tone), text, tone));
    }
    let links: Vec<Value> = crate::pr_detail::links(thread).cloned().collect();
    thread_card(title, lines, theme)
        .children(crate::linked_items::mini_list(&links, theme))
        .into_any_element()
}
