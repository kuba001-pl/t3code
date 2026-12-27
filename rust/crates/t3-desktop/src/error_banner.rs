//! The banner of what went wrong on the open thread or draft (`ThreadErrorBanner.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement as _, IntoElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div,
};
use serde_json::Value;
use t3_client::t3_protocol::shell::{ThreadShell, ThreadStatus};

use crate::alert::{Alert, Tone};
use crate::composer::banners::{CHATGPT_LIMIT, CHATGPT_USAGE_URL, CHATGPT_WORKSPACE_LIMIT};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{Selection, Session, folder_check};
use crate::settings::widgets::{ghost_button, primary_small};
use crate::theme::Theme;
use crate::thread_view::ThreadView;
use crate::ui::link;

/// What `resolveThreadErrorBanner` shows.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Failure {
    thread: String,
    /// Where the agent failed: the same failure of a later run shows again.
    source: Option<String>,
    text: String,
    limit: bool,
    code: Option<String>,
    /// Something the user did failed; putting it away lets a repeat show again.
    local: bool,
}

impl Failure {
    pub fn of(session: &Session) -> Option<Self> {
        let local = session.thread_failure();
        let (thread, id) = match &session.selection {
            Selection::Thread(id) => (session.shell.threads.get(id), id),
            Selection::Draft { id, .. } => (None, id),
            Selection::None => return None,
        };
        let runtime = thread.and_then(Self::of_agent);
        match local {
            // The agent's own error reported once more is still the agent's.
            Some(text)
                if runtime
                    .as_ref()
                    .is_none_or(|agent| agent.text != text.as_ref()) =>
            {
                Some(Self {
                    thread: id.clone(),
                    source: None,
                    text: text.to_string(),
                    limit: false,
                    code: None,
                    local: true,
                })
            }
            _ => runtime,
        }
    }

    fn of_agent(thread: &ThreadShell) -> Option<Self> {
        let field = |name: &str| thread.extra.get(name).and_then(Value::as_str);
        let text = field("lastError").filter(|text| !text.is_empty())?;
        let limit = field("lastErrorClass") == Some("usage_limit");
        // The composer's notice speaks for a run that ran into a limit, and the end of the
        // conversation for a missing folder.
        let limited = limit && thread.status == ThreadStatus::Failed;
        if limited && thread.latest_run_id.is_some() || folder_check::is_about_folder(thread) {
            return None;
        }
        Some(Self {
            thread: thread.id.clone(),
            source: field("lastErrorSource").map(str::to_owned),
            text: text.to_owned(),
            limit,
            code: field("lastErrorCode").map(str::to_owned),
            local: false,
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
    pub fn shows(&self, failure: &Failure) -> bool {
        !self.dismissed.contains(failure)
    }

    pub fn draw(
        &self,
        failure: &Failure,
        theme: &Theme,
        cx: &Context<ThreadView>,
    ) -> Option<AnyElement> {
        if !self.shows(failure) {
            return None;
        }
        let workspace = failure.code.as_deref() == Some(CHATGPT_WORKSPACE_LIMIT);
        let chatgpt = workspace || failure.code.as_deref() == Some(CHATGPT_LIMIT);
        let put_away = {
            let failure = failure.clone();
            cx.listener(move |this, _, _, cx| {
                if failure.local {
                    let thread = failure.thread.clone();
                    this.session()
                        .update(cx, |session, cx| session.forgive(&thread, cx));
                } else {
                    this.failures.dismissed.insert(failure.clone());
                }
                cx.notify();
            })
        };
        let action = div()
            .flex()
            .items_center()
            .gap_1()
            .when(workspace, |row| {
                let label = t("Copy request for admin");
                row.child(
                    primary_small("thread-error-ask-admin", label, None, theme)
                        .on_click(|_, _, cx| crate::composer::banners::copy_admin_request(cx)),
                )
            })
            .when(chatgpt && !workspace, |row| {
                let glyph = Some("external-link");
                row.child(
                    primary_small("thread-error-usage", t("Manage usage"), glyph, theme)
                        .on_click(|_, _, cx| cx.open_url(CHATGPT_USAGE_URL)),
                )
            })
            .child(
                ghost_button("thread-error-dismiss", Some("x"), None, 24., theme)
                    .aria_label(t("Dismiss error"))
                    .on_click(put_away),
            );
        let body = if chatgpt {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .child(t("ChatGPT usage limit reached")),
                )
                .children(workspace.then(|| {
                    t("You've reached your workspace's limit for using your ChatGPT plan in other apps. Copy a request to ask your workspace admin for increased usage limits.")
                }))
                .into_any_element()
        } else {
            self.text(failure, theme, cx)
        };
        let alert = Alert {
            tone: if failure.limit || chatgpt {
                Tone::Warning
            } else {
                Tone::Error
            },
            glyph: if chatgpt {
                "provider-openai"
            } else {
                "circle-alert"
            },
            glyph_ink: chatgpt.then_some(theme.foreground),
            title: None,
            body,
            action: Some(action.into_any_element()),
            compact: false,
            glass: true,
        };
        let card = alert.draw(theme).occlude().max_w(dp(768.));
        Some(card.into_any_element())
    }

    /// `ExpandableText`.
    fn text(&self, failure: &Failure, theme: &Theme, cx: &Context<ThreadView>) -> AnyElement {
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
        div()
            .child(
                div()
                    .when(expands && !expanded, |text| {
                        text.line_clamp(3).text_ellipsis()
                    })
                    .child(text),
            )
            .children(toggle)
            .into_any_element()
    }
}
