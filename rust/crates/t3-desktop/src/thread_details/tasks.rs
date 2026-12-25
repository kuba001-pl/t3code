//! The agent's latest task list (`ThreadDetailsTasks.tsx`): the current step, or all of them.

use std::collections::HashMap;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div,
};
use serde_json::Value;
use t3_client::store::ThreadDetail;

use super::ThreadDetails;
use super::rows::heading;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::nested_scroll;
use crate::theme::Theme;
use crate::ui::icon;

/// `findLatestTaskList`: snapshots do not list plans in run order, so the run's ordinal decides.
fn steps(detail: &ThreadDetail) -> Option<&Vec<Value>> {
    let ordinals: HashMap<&str, u64> = (detail.runs.iter())
        .map(|run| (run.id.as_str(), run.ordinal))
        .collect();
    let latest = (detail.plans.iter())
        .filter(|plan| plan["kind"] == "todo_list" && plan["status"] != "superseded")
        .max_by_key(|plan| {
            let run = plan["runId"].as_str();
            run.and_then(|run| ordinals.get(run)).copied()
        })?;
    latest["steps"].as_array().filter(|steps| !steps.is_empty())
}

impl ThreadDetails {
    pub(super) fn tasks(
        &self,
        compact: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let thread = self.session.read(cx).thread.read(cx);
        let steps = steps(thread.detail.as_ref()?)?;
        let is = |step: &&Value, status: &str| step["status"] == status;
        let done = steps.iter().filter(|step| is(step, "completed")).count();
        let current = (steps.iter().find(|step| is(step, "running")))
            .or_else(|| steps.iter().find(|step| is(step, "pending")));
        let muted = theme.muted_foreground;
        let count = div()
            .flex_none()
            .text_size(dp(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if done == steps.len() {
                theme.success_foreground
            } else {
                muted
            })
            .child(format!("{done}/{}", steps.len()));
        let text = |step: &Value| step["text"].as_str().unwrap_or_default().to_owned();
        if compact {
            let row = div()
                .flex()
                .items_center()
                .gap_2()
                .h(dp(24.))
                .px(dp(10.))
                .text_xs()
                .child(div().flex_none().text_color(muted).child(t("Tasks")))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.foreground.opacity(0.8))
                        .child(current.map_or(t("All done").into(), text)),
                )
                .child(count);
            return Some(row.into_any_element());
        }
        let expanded = self.tasks_expanded;
        let hover = theme.accent;
        let toggle = div()
            .id("details-tasks-toggle")
            .flex()
            .items_center()
            .gap(dp(6.))
            .h(dp(20.))
            .px(dp(6.))
            .rounded(dp(6.))
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(count)
            .child(icon(
                if expanded {
                    "chevron-down"
                } else {
                    "chevron-right"
                },
                dp(12.),
                muted,
            ))
            .on_click(cx.listener(|this, _, _, cx| {
                this.tasks_expanded = !this.tasks_expanded;
                cx.notify();
            }));
        let shown: Vec<&Value> = if expanded {
            steps.iter().collect()
        } else {
            current.into_iter().collect()
        };
        let empty = shown.is_empty().then(|| {
            div()
                .px(dp(10.))
                .py_1()
                .text_color(muted.opacity(0.6))
                .child(t("All done"))
        });
        let rows = shown.into_iter().map(|step| {
            let (glyph, mark, ink) = match step["status"].as_str() {
                Some("completed") => ("check", theme.success_foreground, muted.opacity(0.6)),
                Some("running") => ("circle-dot", theme.primary, theme.foreground.opacity(0.9)),
                _ => ("circle", muted.opacity(0.4), muted),
            };
            let took = step["durationMs"].as_f64().map(|ms| {
                crate::prefs::tabular(div())
                    .flex_none()
                    .text_size(dp(10.))
                    .line_height(dp(16.))
                    .text_color(muted.opacity(0.5))
                    .child(crate::time::format_duration(ms / 1000.))
            });
            div()
                .flex()
                .flex_none()
                .items_start()
                .gap_2()
                .px(dp(10.))
                .py_1()
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .h(dp(16.))
                        .items_center()
                        .child(icon(glyph, dp(14.), mark)),
                )
                .child(div().flex_1().min_w_0().text_color(ink).child(text(step)))
                .children(took)
        });
        let list = div()
            .id("details-tasks")
            .flex()
            .flex_col()
            .max_h(dp(192.))
            .text_xs()
            .line_height(dp(16.))
            .children(empty)
            .children(rows)
            .when(expanded, |list| nested_scroll(list, &self.tasks_scroll));
        Some(
            div()
                .child(heading(t("Tasks"), Some(toggle.into_any_element()), theme))
                .child(list)
                .into_any_element(),
        )
    }
}
