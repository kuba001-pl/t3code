//! The banner of what the open thread's agent failed with (`ThreadErrorBanner.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div,
};
use serde_json::Value;
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::ghost_button;
use crate::theme::{Theme, radius_xl};
use crate::thread_view::ThreadView;
use crate::ui::{icon, link};

/// `runtimeError`, with the run it came from: the same failure of a later run shows again.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Failure {
    thread: String,
    run: Option<String>,
    text: String,
    limit: bool,
}

impl Failure {
    pub fn of(thread: &ThreadShell) -> Option<Self> {
        let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
        let text = field("lastError").filter(|text| !text.is_empty())?;
        let limit = field("lastErrorClass") == Some("usage_limit");
        // The composer's notice speaks for a run that ran into a limit.
        if limit && thread.status == ThreadStatus::Failed && thread.latest_run_id.is_some() {
            return None;
        }
        Some(Self {
            thread: thread.id.clone(),
            run: thread.latest_run_id.clone(),
            text: text.to_owned(),
            limit,
        })
    }

    /// `getThreadErrorBannerMessage`.
    fn message(&self) -> String {
        serde_json::from_str::<Value>(&self.text)
            .ok()
            .and_then(|payload| payload["error"]["message"].as_str().map(str::to_owned))
            .filter(|message| !message.trim().is_empty())
            .unwrap_or_else(|| self.text.clone())
    }
}

/// The failures put away and the one shown in full.
#[derive(Default)]
pub struct State {
    dismissed: std::collections::HashSet<Failure>,
    expanded: Option<Failure>,
}

impl State {
    pub fn draw(
        &self,
        failure: &Failure,
        theme: &Theme,
        cx: &Context<ThreadView>,
    ) -> Option<AnyElement> {
        if self.dismissed.contains(failure) {
            return None;
        }
        let (tint, ink) = if failure.limit {
            (theme.warning, theme.warning_foreground)
        } else {
            (theme.destructive, theme.error_foreground)
        };
        let message = failure.message();
        let expands = message != failure.text
            || failure.text.encode_utf16().count() > 180
            || failure.text.contains('\n');
        let expanded = self.expanded.as_ref() == Some(failure);
        let toggle = expands.then(|| {
            let label = if expanded {
                t("Show less")
            } else {
                t("Show full error")
            };
            let failure = failure.clone();
            let open = cx.listener(move |this, _, _, cx| {
                this.failures.expanded = (!expanded).then(|| failure.clone());
                cx.notify();
            });
            div()
                .flex()
                .mt_1()
                .child(link("thread-error-more", label, true, theme).on_click(open))
        });
        let text = if expanded {
            failure.text.clone()
        } else {
            message
        };
        let put_away = {
            let failure = failure.clone();
            cx.listener(move |this, _, _, cx| {
                this.failures.dismissed.insert(failure.clone());
                cx.notify();
            })
        };
        let line = || div().flex().flex_none().items_center().h(dp(20.));
        let alert = div()
            .occlude()
            .max_w(dp(768.))
            .rounded(radius_xl())
            .border_1()
            .border_color(tint.opacity(0.32))
            .bg(crate::theme::mix(tint, theme.background, 0.04))
            .px(dp(14.))
            .py_3()
            .text_sm()
            .line_height(dp(20.))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .min_h(dp(24.))
                    .pt(dp(2.))
                    .child(line().child(icon("circle-alert", dp(16.), tint)))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_color(ink.opacity(0.8))
                            .child(
                                div()
                                    .when(expands && !expanded, |text| text.line_clamp(3))
                                    .child(text),
                            )
                            .children(toggle),
                    )
                    .child(
                        line().child(
                            ghost_button("thread-error-dismiss", Some("x"), None, 24., theme)
                                .aria_label(t("Dismiss error"))
                                .on_click(put_away),
                        ),
                    ),
            );
        Some(
            div()
                .flex()
                .justify_center()
                .px_4()
                .pt_3()
                .child(alert)
                .into_any_element(),
        )
    }
}
