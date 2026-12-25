//! What stands where the composer would in a provider's own subagent, which takes no messages
//! (`ProviderSubagentBar.tsx`, `ReadOnlyComposerBar.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, Entity, FontWeight, IntoElement, ParentElement, Render, SharedString,
    Styled, Task, Window, div,
};
use t3_client::t3_protocol::common::CreationSource;
use t3_client::t3_protocol::shell::ThreadShell;

use super::logic::is_active;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::Theme;
use crate::time::{format_duration, now_ms, parse_iso_ms, until_next};
use crate::ui::theme;

/// `isProviderNativeSubagentThread`.
pub fn is_provider_subagent(thread: &ThreadShell) -> bool {
    thread.creation_source == CreationSource::Provider
        && thread.lineage.relationship_to_parent.as_deref() == Some("subagent")
}

/// "Working 12s": the provider's own turn, counted on while it runs.
pub struct BarStatus {
    session: Entity<Session>,
    tick: Option<Task<()>>,
}

impl BarStatus {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        let thread = session.read(cx).thread.clone();
        cx.observe(&thread, |_, _, cx| cx.notify()).detach();
        Self {
            session,
            tick: None,
        }
    }
}

impl Render for BarStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let detail = self.session.read(cx).thread.read(cx).detail.as_ref();
        let turn = detail.and_then(|detail| detail.own_turn.as_ref());
        let status = turn.and_then(|turn| turn["status"].as_str());
        let live = status.is_some_and(is_active);
        let at = |key: &str| parse_iso_ms(turn?[key].as_str()?);
        let end = if live {
            Some(now_ms())
        } else {
            at("completedAt")
        };
        let span = at("startedAt").zip(end);
        let text = status_text(status, span.map(|(start, end)| (end - start) / 1000));
        self.tick = live.then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(until_next(1000)).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
        });
        div()
            .min_w_0()
            .truncate()
            .text_color(theme(cx).muted_foreground)
            .child(text)
    }
}

/// `formatProviderSubagentStatus`.
fn status_text(status: Option<&str>, seconds: Option<i64>) -> String {
    let Some(status) = status else {
        return t("Starting").into();
    };
    let label = match status {
        "idle" => t("Idle"),
        "waiting" => t("Waiting"),
        "completed" => t("Completed"),
        "interrupted" => t("Interrupted"),
        "failed" => t("Failed"),
        "cancelled" | "rolled_back" => t("Cancelled"),
        _ => t("Working"),
    };
    #[allow(clippy::cast_precision_loss)]
    let elapsed = seconds.map(|seconds| format_duration(seconds.max(1) as f64));
    match elapsed {
        Some(elapsed) if status == "completed" => {
            tr!("{label} in {elapsed}", label, elapsed)
        }
        Some(elapsed) if is_active(status) => tr!("{label} {elapsed}", label, elapsed),
        _ => label.into(),
    }
}

/// The bar inside the composer's card. `width` is the composer's own: a narrow one stacks the
/// status under the name and drops the note.
pub fn bar(
    glyph: AnyElement,
    model: SharedString,
    effort: Option<SharedString>,
    status: Entity<BarStatus>,
    open_parent: Option<AnyElement>,
    width: f32,
    theme: &Theme,
) -> Div {
    let narrow = width <= 560.;
    let lead = div()
        .flex()
        .min_w_0()
        .max_w_full()
        .items_center()
        .gap_2()
        .child(glyph)
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(model),
        )
        .children(effort.map(|effort| {
            div()
                .flex_none()
                .text_color(theme.muted_foreground)
                .child(effort)
        }));
    div()
        .flex()
        .items_center()
        .gap_3()
        .min_h(dp(48.))
        .py_2()
        .pl(dp(20.))
        .pr_2()
        .text_sm()
        .line_height(dp(20.))
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .map(|line| {
                    if narrow {
                        line.flex_col().gap(dp(2.))
                    } else {
                        line.items_center().gap_3()
                    }
                })
                .child(lead)
                .child(
                    div()
                        .min_w_0()
                        .when(narrow, |status| status.text_xs().line_height(dp(16.)))
                        .child(status),
                ),
        )
        .when(width > 640., |bar| {
            bar.child(
                div()
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .child(t("Runs on its own")),
            )
        })
        .children(open_parent)
}

#[cfg(test)]
mod tests {
    use super::status_text;

    #[test]
    fn a_provider_subagent_says_how_long_it_ran() {
        assert_eq!(status_text(None, None), "Starting");
        assert_eq!(status_text(Some("running"), Some(0)), "Working 1s");
        assert_eq!(
            status_text(Some("completed"), Some(65)),
            "Completed in 1m 5s"
        );
        assert_eq!(status_text(Some("failed"), Some(65)), "Failed");
    }
}
