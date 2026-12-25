//! "Compact before sending": a Claude thread left alone until its cache is gone first summarizes
//! its history (`compactBeforeSendTokens`, `ComposerPrimaryActions`'s toggle).

use std::collections::HashSet;
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Task, div,
};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{ModelSelection, RunStatus, ThreadId};
use t3_client::t3_protocol::config::ServerProvider;
use t3_client::t3_protocol::thread::{RuntimeRequestStatus, TurnItemBody};

use super::Composer;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::{Theme, radius};
use crate::thread_details::gauges;
use crate::ui::{Tipped, icon};

/// `COMPACTION_SUGGESTION_MIN_TOKENS` and `CLAUDE_RESUME_COMPACTION_FALLBACK_MS`.
const MIN_TOKENS: f64 = 200_000.;
const CACHE_MS: f64 = 70. * 60_000.;

#[derive(Default)]
pub(super) struct Compact {
    /// Threads whose next message keeps the whole history.
    keep: HashSet<ThreadId>,
    /// Draws the button once the cache is gone, for the moment it was started for.
    wait: Option<(i64, Task<()>)>,
}

/// `resolvePendingHandoff`: the next message goes to another provider conversation.
fn hands_over(detail: &ThreadDetail, to: &ServerProvider, providers: &[ServerProvider]) -> bool {
    let started = detail.runs.iter().rev().find(|run| {
        let handed = run
            .extra
            .get("contextHandoffId")
            .is_some_and(|id| !id.is_null());
        run.status != RunStatus::RolledBack
            && (run.started_at.is_some() || run.status == RunStatus::Starting && handed)
    });
    let Some(from) = started.map(|run| &run.model_selection.instance_id) else {
        return false;
    };
    if *from == to.instance_id {
        return false;
    }
    let group = |provider: &ServerProvider| {
        let continuation = provider.extra.get("continuation")?;
        Some(continuation["groupKey"].as_str()?.to_owned())
    };
    let source = providers
        .iter()
        .find(|provider| provider.instance_id == *from);
    source.is_none_or(|source| {
        source.driver != to.driver || group(source).is_none() || group(source) != group(to)
    })
}

/// `resolveIdleCompaction`.
fn mode(session: &Session, instance: &str) -> String {
    let settings = &session.server_settings;
    let own = settings["providerInstances"][instance]["config"]["idleCompaction"].as_str();
    let legacy = &settings["compactIdleThreads"];
    own.filter(|own| *own != "default")
        .or_else(|| settings["idleCompaction"].as_str())
        .or_else(|| legacy.as_str())
        .unwrap_or(if *legacy == true {
            "beforeCacheExpires"
        } else {
            "onReturn"
        })
        .to_owned()
}

/// `hasDismissedResumeCompaction`: "Don't ask again" once answered Claude's own question.
fn is_dismissed(detail: &ThreadDetail) -> bool {
    detail.runtime_requests.iter().any(|request| {
        let answers = request
            .extra
            .get("answers")
            .and_then(|answers| answers.as_object());
        request.is_question()
            && request.status == RuntimeRequestStatus::Resolved
            && answers.into_iter().flatten().any(|(question, answer)| {
                question.starts_with("This session is ")
                    && question.ends_with(" tokens. Compact it before continuing?")
                    && answer == "Don't ask again"
            })
    })
}

/// A typed `/compact` is the compaction already.
fn is_compact(text: &str) -> bool {
    let command = text.split_whitespace().next().unwrap_or_default();
    text.starts_with('/') && command.eq_ignore_ascii_case("/compact")
}

/// The tokens a send would compact first, and when that starts to hold.
fn due(session: &Session, model: &ModelSelection, cx: &App) -> Option<(f64, i64)> {
    let detail = session.thread.read(cx).detail.as_ref()?;
    let provider = (session.providers.iter())
        .find(|provider| provider.instance_id == model.instance_id)
        .filter(|provider| provider.driver == "claudeAgent")?;
    let pending = |status| status == RuntimeRequestStatus::Pending;
    let written = detail.rows.iter().any(|row| {
        matches!(&row.item.body, TurnItemBody::UserMessage { text, attachments, .. }
            if !attachments.is_empty() || !text.trim().eq_ignore_ascii_case("/compact"))
    });
    let blocked = !written
        || detail.activity_run().is_some()
        || !(provider.slash_commands.iter()).any(|command| command["name"] == "compact")
        || detail
            .runtime_requests
            .iter()
            .any(|request| pending(request.status))
        || detail.runs.iter().any(|run| {
            run.status == RunStatus::Queued
                && run.extra.get("queueHeld").is_some_and(|held| *held == true)
        })
        || mode(session, &provider.instance_id) == "off"
        || hands_over(detail, provider, &session.providers)
        || is_dismissed(detail)
        || session.missing_folder().is_some();
    if blocked {
        return None;
    }
    let usage = gauges::context_usage(detail)?;
    let at = crate::time::parse_iso_ms(usage.updated_at.as_deref()?)?;
    let from = at + usage.cache_ttl.unwrap_or(CACHE_MS) as i64;
    (usage.used >= MIN_TOKENS).then_some((usage.used, from))
}

impl Composer {
    /// What the button shows, and what a send compacts first unless the thread keeps its history.
    pub(super) fn compactable(&self, cx: &App) -> Option<f64> {
        if self.editing.is_some() || self.is_fresh(cx) || self.is_running(cx) {
            return None;
        }
        let (tokens, from) = due(self.session.read(cx), &self.effective_model(cx)?, cx)?;
        (crate::time::now_ms() >= from).then_some(tokens)
    }

    pub(super) fn compacts_before(&self, text: &str, cx: &App) -> bool {
        let keeps =
            (self.open_thread(cx)).is_some_and(|thread| self.compact.keep.contains(&thread));
        !keeps && !is_compact(text) && self.compactable(cx).is_some()
    }

    pub(super) fn await_compaction(&mut self, cx: &mut Context<Self>) {
        let model = self.effective_model(cx);
        let from = model
            .and_then(|model| due(self.session.read(cx), &model, cx))
            .map(|(_, from)| from)
            .filter(|from| *from > crate::time::now_ms());
        if self.compact.wait.as_ref().map(|(from, _)| *from) == from {
            return;
        }
        self.compact.wait = from.map(|from| {
            let left = u64::try_from(from - crate::time::now_ms()).unwrap_or_default();
            let task = cx.spawn(async move |this, cx| {
                let timer = cx
                    .background_executor()
                    .timer(Duration::from_millis(left + 50));
                timer.await;
                let _ = this.update(cx, |_, cx| cx.notify());
            });
            (from, task)
        });
    }

    pub(super) fn compact_toggle(
        &self,
        tokens: f64,
        named: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let thread = self.open_thread(cx)?;
        let keeps = self.compact.keep.contains(&thread);
        let tokens = gauges::tokens(tokens);
        let (says, click) = if keeps {
            (
                tr!("Next send keeps all {tokens} tokens.", tokens),
                t("Click to compact first"),
            )
        } else {
            (
                tr!("Next send compacts {tokens} tokens first.", tokens),
                t("Click to keep full history"),
            )
        };
        let (hover, ink) = (theme.accent, theme.foreground);
        let button = div()
            .id("compact-toggle")
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(6.))
            .h(dp(28.))
            .px_2()
            .rounded(radius())
            .text_sm()
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(theme.foreground.opacity(0.8))
            .cursor_pointer()
            .when(!keeps, |button| {
                button.bg(theme.accent.opacity(0.6)).text_color(ink)
            })
            .hover(move |style| style.bg(hover).text_color(ink))
            .tip(format!("{says}\n{click}"))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.compact.keep.remove(&thread) {
                    this.compact.keep.insert(thread.clone());
                }
                cx.notify();
            }))
            .child(icon("minimize-2", dp(16.), theme.muted_foreground))
            .when(named, |button| {
                button.child(if keeps { t("Keep") } else { t("Compact") })
            })
            .child(div().text_color(theme.muted_foreground).child(tokens));
        Some(button.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::is_compact;

    #[test]
    fn a_typed_compact_is_not_compacted_first() {
        assert!(is_compact("/compact"));
        assert!(is_compact("/COMPACT keep the plan"));
        assert!(!is_compact("/compaction"));
        assert!(!is_compact("run /compact"));
    }
}
