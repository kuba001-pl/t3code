//! Notices above the card that say why sending needs a second look: a spent usage limit
//! (`UsageLimitRecoveryBanner.tsx`), a stand-in model and `/usage-limits`
//! (`ComposerUsageLimits.tsx`), and a checkout that left the thread's branch
//! (`ThreadActivityBanners.tsx`).

use std::collections::HashSet;
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, ClipboardItem, Context, Div, Entity, FontWeight, InteractiveElement, ParentElement,
    StatefulInteractiveElement, Styled, Task, WeakEntity, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadStatus;

use super::{Composer, Tint, notice_button, notice_dismiss, notice_row};
use crate::branch_toolbar::BranchToolbar;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Selection;
use crate::settings::store::client_read;
use crate::theme::Theme;
use crate::time;
use crate::toast::{self, Kind, Toast};
use crate::ui::{Tipped as _, icon};
use crate::usage::compact::{self, Report};

pub const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/#settings/Usage";
pub const CHATGPT_LIMIT: &str = "subscription_sharing_usage_limit_exceeded";
pub const CHATGPT_WORKSPACE_LIMIT: &str =
    "subscription_sharing_workplace_individual_usage_limit_exceeded";
/// OpenAI's partner guidelines fix this wording.
const ADMIN_REQUEST: &str = "I've reached the limit for using my ChatGPT plan in T3 Code. Could you increase our workspace's usage limits so I can continue?\n\nGo to admin.openai.com → Workspace → Usage limits. Thank you!";

pub fn copy_admin_request(cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(ADMIN_REQUEST.into()));
    let copied = Toast::new(Kind::Success, t("Request copied"));
    toast::show(
        copied.description(t("Send it to your workspace admin.")),
        cx,
    );
}

#[derive(Default)]
pub(super) struct Banners {
    /// The thread whose recovery is being changed.
    recovering: Option<ThreadId>,
    /// Draws again when a reset time passes.
    deadline: Option<(i64, Task<()>)>,
    /// `/usage-limits`, and what it was asked for.
    limits: Option<(LimitsKey, Report)>,
    /// The fallback notices put away, by provider and reset time.
    dismissed_fallback: Option<String>,
    toolbar: Option<WeakEntity<BranchToolbar>>,
    /// The mismatch shown already, which stays when the prompt is emptied.
    revealed: Option<String>,
    dismissed: HashSet<String>,
    restoring: Option<ThreadId>,
}

/// The thread, provider and run: spending on goes with any of them, so the limits close.
#[derive(Clone, PartialEq)]
pub(super) struct LimitsKey {
    thread: ThreadId,
    provider: String,
    run: Option<String>,
    request: Option<String>,
}

/// A failed run that hit a usage limit, and what the server does about it.
struct Recovery {
    thread: ThreadId,
    run: String,
    code: Option<String>,
    resets: Option<String>,
    can_schedule: bool,
    /// The server resumes it at the reset.
    scheduled: bool,
    /// The recovery's own snooze is still running.
    snoozed: bool,
    snoozed_until: Option<String>,
}

fn passed(iso: Option<&str>) -> bool {
    iso.and_then(time::parse_iso_ms)
        .is_some_and(|at| at <= time::now_ms())
}

impl Recovery {
    /// `limitRecoveryScheduleState`.
    fn shown_at(&self) -> Option<&String> {
        let ms = |iso: &String| time::parse_iso_ms(iso);
        let later = self.snoozed_until.as_ref().filter(|until| {
            self.can_schedule && self.scheduled && ms(until) > self.resets.as_ref().and_then(ms)
        });
        later.or(self.resets.as_ref())
    }

    fn says(&self) -> String {
        let resets = self.resets.as_deref();
        let resumes = self.can_schedule && self.scheduled;
        match self.shown_at() {
            Some(at) if resumes && !passed(Some(at)) => {
                tr!("Resumes {time}", time = time::upcoming(at))
            }
            _ => match resets {
                None => t("Reset time unavailable; retry manually").into(),
                Some(at) if passed(resets) => tr!("Reset {time}", time = time::upcoming(at)),
                Some(at) => tr!("Resets {time}", time = time::upcoming(at)),
            },
        }
    }
}

impl Composer {
    /// The strip that knows which branch the checkout is on.
    pub fn follow_toolbar(&mut self, toolbar: &Entity<BranchToolbar>, cx: &mut Context<Self>) {
        self.banners.toolbar = Some(toolbar.downgrade());
        self._subscriptions.push(cx.observe(toolbar, |this, _, cx| {
            this.reveal_mismatch(cx);
            cx.notify();
        }));
    }

    fn recovery(&self, cx: &App) -> Option<Recovery> {
        let session = self.session.read(cx);
        let Selection::Thread(id) = &session.selection else {
            return None;
        };
        let thread = session.shell.threads.get(id)?;
        let text = |field: &str| {
            let value = thread.extra.get(field).and_then(Value::as_str);
            value.map(str::to_owned)
        };
        if thread.status != ThreadStatus::Failed
            || text("lastErrorClass").as_deref() != Some("usage_limit")
        {
            return None;
        }
        let run = thread.latest_run_id.clone()?;
        let resets = text("usageLimitResetAt");
        let snoozed_until = text("snoozedUntil");
        let detail = session.thread.read(cx).detail.as_ref();
        let stopped = detail
            .and_then(|detail| detail.runs.iter().find(|entry| entry.id == run))
            .and_then(|entry| entry.completed_at.clone())
            .unwrap_or_else(|| thread.updated_at.clone());
        let ms = |iso: Option<&String>| iso.and_then(|iso| time::parse_iso_ms(iso));
        let can_schedule = thread.settled_override.as_deref() != Some("settled")
            && thread.pending_runtime_request.is_none()
            && resets.is_some()
            && ms(resets.as_ref()) > time::parse_iso_ms(&stopped);
        let held = thread.extra.get("limitRecovery").filter(|recovery| {
            recovery["runId"] == run.as_str() && recovery["resetAt"].as_str() == resets.as_deref()
        });
        let flag = |name: &str| held.is_some_and(|recovery| recovery[name] == true);
        let owns_snooze = flag("snooze")
            && snoozed_until.is_some()
            && ms(snoozed_until.as_ref()) == ms(resets.as_ref());
        Some(Recovery {
            thread: id.clone(),
            code: text("lastErrorCode"),
            can_schedule,
            scheduled: flag("autoResume"),
            snoozed: owns_snooze && !passed(resets.as_deref()),
            run,
            resets,
            snoozed_until,
        })
    }

    /// One draw when the time in the notice passes.
    pub(super) fn await_reset(&mut self, cx: &mut Context<Self>) {
        let now = time::now_ms();
        let next = self.recovery(cx).and_then(|recovery| {
            let times = [recovery.shown_at(), recovery.resets.as_ref()];
            let times = times.into_iter().flatten();
            let ahead = times.filter_map(|iso| time::parse_iso_ms(iso).filter(|at| *at > now));
            ahead.min()
        });
        if self.banners.deadline.as_ref().map(|(at, _)| *at) == next {
            return;
        }
        self.banners.deadline = next.map(|at| {
            let left = u64::try_from(at - now).unwrap_or_default();
            let task = cx.spawn(async move |this, cx| {
                let timer = cx.background_executor();
                timer.timer(Duration::from_millis(left + 50)).await;
                let _ = this.update(cx, |this, cx| {
                    this.banners.deadline = None;
                    this.await_reset(cx);
                    cx.notify();
                });
            });
            (at, task)
        });
    }

    fn change_recovery(&mut self, resume: bool, cx: &mut Context<Self>) {
        let Some(recovery) = self.recovery(cx) else {
            return;
        };
        if self.banners.recovering.is_some() {
            return;
        }
        let failure = if resume {
            t("Could not change auto-resume")
        } else {
            t("Could not snooze thread")
        };
        if !resume && !recovery.snoozed && passed(recovery.resets.as_deref()) {
            let text = t("The reset time has passed. Retry the thread manually.");
            toast::show(Toast::new(Kind::Error, failure).description(text), cx);
            cx.notify();
            return;
        }
        let mut change = json!({"runId": recovery.run, "resetAt": recovery.resets});
        if resume {
            change["autoResume"] = (!recovery.scheduled).into();
        } else {
            change["snooze"] = (!recovery.snoozed).into();
        }
        self.banners.recovering = Some(recovery.thread.clone());
        cx.notify();
        let this = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            session.thread_command(
                "thread.metadata.update",
                &recovery.thread,
                json!({ "limitRecovery": change }),
                cx,
                move |_, error, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.banners.recovering = None;
                        cx.notify();
                    });
                    if let Some(error) = error {
                        toast::show(Toast::new(Kind::Error, failure).description(error), cx);
                    }
                },
            );
        });
    }

    /// `useUsageLimitRecoveryBannerItem`.
    pub(super) fn recovery_notice(&self, theme: &Theme, cx: &Context<Self>) -> Option<(Div, Tint)> {
        let recovery = self.recovery(cx)?;
        let saving = self.banners.recovering.as_ref() == Some(&recovery.thread);
        let reset = passed(recovery.resets.as_deref());
        let act = |id: &'static str, label: &'static str, off: bool, resume: bool| {
            let label = if saving { t("Saving...") } else { label };
            crate::ui::link(id, label, false, theme)
                .when(off, |link| link.opacity(0.64).cursor_default())
                .when(!off, |link| {
                    link.on_click(cx.listener(move |this, _, _, cx| {
                        this.change_recovery(resume, cx);
                    }))
                })
        };
        let schedule = recovery.can_schedule.then(|| {
            let resume = match (recovery.scheduled, reset) {
                (true, _) => t("Cancel auto-resume"),
                (false, true) => t("Resume now"),
                (false, false) => t("Resume at reset"),
            };
            let snooze = if recovery.snoozed {
                t("Wake now")
            } else {
                t("Snooze until reset")
            };
            let spent = saving || (!recovery.snoozed && reset);
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x_3()
                .gap_y_1()
                .px_1()
                .child(act("limit-resume", resume, saving, true))
                .child(act("limit-snooze", snooze, spent, false))
        });
        let workspace = recovery.code.as_deref() == Some(CHATGPT_WORKSPACE_LIMIT);
        let chatgpt = workspace || recovery.code.as_deref() == Some(CHATGPT_LIMIT);
        let actions = div().flex().flex_none().items_center().gap_1();
        let actions = actions.children(schedule);
        let tint = Tint::of(theme.warning, 0.28, theme);
        if !chatgpt {
            let title = t("Usage limit reached");
            let row = notice_row("gauge", title, recovery.says(), actions, theme);
            return Some((row, tint));
        }
        let (says, action) = if workspace {
            (
                t("You've reached your workspace's limit for using your ChatGPT plan in other apps.")
                    .to_owned(),
                notice_button("limit-ask-admin", t("Copy request for admin"), theme).on_click(
                    |_, _, cx| copy_admin_request(cx),
                ),
            )
        } else {
            (
                recovery.says(),
                notice_button("limit-manage", t("Manage usage"), theme)
                    .on_click(|_, _, cx| cx.open_url(CHATGPT_USAGE_URL)),
            )
        };
        let title = t("ChatGPT usage limit reached");
        let actions = actions.child(action);
        let row = notice_row("provider-openai", title, says, actions, theme);
        Some((row, tint))
    }

    /// `modelFallbackBannerItem`.
    pub(super) fn fallback_notice(&self, theme: &Theme, cx: &Context<Self>) -> Option<Div> {
        let fallback = self.session.read(cx).draft_fallback(cx)?;
        let resets = fallback.resets_at.as_deref();
        let key = format!(
            "{}:{}",
            fallback.default.instance_id,
            resets.unwrap_or_default()
        );
        if self.banners.dismissed_fallback.as_ref() == Some(&key) {
            return None;
        }
        let provider = fallback.default_provider;
        let says = match resets {
            Some(at) => tr!(
                "{provider} is out of usage · resets {time}",
                provider,
                time = time::upcoming(at)
            ),
            None => tr!("{provider} is out of usage", provider),
        };
        let default = fallback.default;
        let instead = notice_button(
            "use-default-model",
            tr!("Use {model}", model = fallback.default_model),
            theme,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            let model = default.clone();
            this.session
                .update(cx, |session, cx| session.pick_model(model, cx));
        }));
        let dismiss = notice_dismiss(
            "dismiss-fallback",
            t("Dismiss fallback model notice"),
            theme,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.banners.dismissed_fallback = Some(key.clone());
            cx.notify();
        }));
        Some(notice_row(
            "gauge",
            tr!("Using {model}", model = fallback.model),
            says,
            div().flex().flex_none().child(instead).child(dismiss),
            theme,
        ))
    }

    fn limits_key(&self, cx: &App) -> Option<LimitsKey> {
        let session = self.session.read(cx);
        let thread = session.surface_thread_id()?;
        let shell = session.shell.threads.get(&thread);
        let request = shell.and_then(|shell| shell.pending_runtime_request.as_ref());
        Some(LimitsKey {
            provider: self.effective_model(cx)?.instance_id,
            run: shell.and_then(|shell| shell.latest_run_id.clone()),
            request: request.map(|request| request.created_at.clone()),
            thread,
        })
    }

    fn driver(&self, cx: &App) -> Option<String> {
        let model = self.effective_model(cx)?;
        let mut providers = self.session.read(cx).providers.iter();
        let provider = providers.find(|provider| provider.instance_id == model.instance_id)?;
        Some(provider.driver.clone())
    }

    /// Whether `/usage-limits` is T3 Code's own command here.
    pub(super) fn usage_limits_offered(&self, cx: &App) -> bool {
        self.editing.is_none()
            && self.attached(cx).is_empty()
            && self
                .driver(cx)
                .is_some_and(|driver| compact::offered(self.session.read(cx), &driver))
    }

    /// `openUsageLimits`: false when there is nothing to show.
    pub(super) fn open_usage_limits(&mut self, cx: &mut Context<Self>) -> bool {
        let report = self
            .driver(cx)
            .and_then(|driver| Report::of(self.session.read(cx), &driver, time::now_ms()));
        self.banners.limits = self.limits_key(cx).zip(report);
        cx.notify();
        if self.banners.limits.is_none() {
            let title = t("Usage limits are unavailable for this provider");
            toast::show(Toast::new(Kind::Info, title), cx);
            return false;
        }
        true
    }

    /// Takes in what the shown limits have become, and closes them once their quota is spent on.
    pub(super) fn follow_limits(&mut self, cx: &mut Context<Self>) {
        let Some((key, report)) = &self.banners.limits else {
            return;
        };
        // Without a provider the machine is reconnecting.
        let (Some(now), Some(driver)) = (self.limits_key(cx), self.driver(cx)) else {
            return;
        };
        let next = (now == *key)
            .then(|| Report::of(self.session.read(cx), &driver, report.now))
            .flatten();
        self.banners.limits = Some(now).zip(next);
    }

    /// `usageLimitsBannerItem`.
    pub(super) fn limits_notice(&self, theme: &Theme, cx: &Context<Self>) -> Option<Div> {
        let (_, report) = self.banners.limits.as_ref()?;
        let dismiss = notice_dismiss("dismiss-limits", t("Dismiss usage limits"), theme).on_click(
            cx.listener(|this, _, _, cx| {
                this.banners.limits = None;
                cx.notify();
            }),
        );
        let row = notice_row("gauge", t("Usage limits"), report.summary(), dismiss, theme);
        let show_used = client_read("usageLimitsShowUsed", cx) == true;
        Some(
            div().flex().flex_col().child(row).child(
                div()
                    .id("usage-limits-body")
                    .pl(dp(28.))
                    .max_h(dp(224.))
                    .overflow_y_scroll()
                    .child(report.body(show_used, theme.composer, theme)),
            ),
        )
    }

    /// The branch the thread ran on, the current one, the checkout and the mismatch's key.
    fn mismatch(&self, cx: &App) -> Option<(String, String, String, String)> {
        let toolbar = self.banners.toolbar.as_ref()?.upgrade()?;
        let (thread, ran_on, current, cwd) = toolbar.read(cx).mismatch()?;
        if self.open_thread(cx).as_ref() != Some(thread) {
            return None;
        }
        let key = format!("{thread}:{ran_on}:{current}");
        Some((ran_on, current, cwd, key))
    }

    /// The turn that is sent now takes the thread to the branch its checkout is on.
    pub(super) fn note_branch(&self, cx: &mut Context<Self>) {
        let moved = self.mismatch(cx).map(|(_, current, ..)| current);
        let moved = self.open_thread(cx).zip(moved);
        self.session
            .update(cx, |session, _| session.moved_branch = moved);
    }

    /// The composer's focus says nothing about the user's intent, so the notice waits for a
    /// prompt (`shouldShowBranchMismatchBanner`), then stays.
    pub(super) fn reveal_mismatch(&mut self, cx: &mut Context<Self>) {
        let key = self.mismatch(cx).map(|(.., key)| key);
        if key.is_none() {
            self.banners.revealed = None;
        } else if self.banners.revealed != key {
            let written = !self.input.read(cx).value().trim().is_empty()
                || !self.attached(cx).is_empty()
                || !self.terminal_contexts.is_empty();
            self.banners.revealed = key.filter(|_| written);
        }
    }

    fn restore_branch(&mut self, cx: &mut Context<Self>) {
        let Some((branch, _, cwd, _)) = self.mismatch(cx) else {
            return;
        };
        let Some(thread) = self.open_thread(cx) else {
            return;
        };
        if self.banners.restoring.is_some() {
            return;
        }
        self.banners.restoring = Some(thread);
        cx.notify();
        let input = json!({"cwd": cwd, "refName": branch});
        let this = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            session.rpc("vcs.switchRef", input, cx, move |_, result, cx| {
                let _ = this.update(cx, |this, cx| {
                    this.banners.restoring = None;
                    cx.notify();
                });
                if let Err(error) = result {
                    let failed = Toast::new(Kind::Error, t("Failed to switch checkout"));
                    toast::show(failed.description(error), cx);
                }
            });
        });
    }

    /// `branchMismatchBannerItem`.
    pub(super) fn mismatch_notice(&self, theme: &Theme, cx: &Context<Self>) -> Option<Div> {
        let (ran_on, current, _, key) = self.mismatch(cx)?;
        if self.banners.revealed.as_ref() != Some(&key) || self.banners.dismissed.contains(&key) {
            return None;
        }
        let restoring = self.banners.restoring == self.open_thread(cx);
        let off = restoring || !self.session.read(cx).may("source-control:write");
        let label = if restoring {
            t("Restoring...")
        } else {
            t("Restore branch")
        };
        let restore = notice_button("restore-branch", label, theme)
            .when(off, |button| button.opacity(0.64).cursor_default())
            .when(!off, |button| {
                button.on_click(cx.listener(|this, _, _, cx| this.restore_branch(cx)))
            });
        let dismiss = notice_dismiss("dismiss-mismatch", t("Dismiss branch change notice"), theme)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.banners.dismissed.insert(key.clone());
                cx.notify();
            }));
        let tip = tr!(
            "This thread last ran on {}. Sending will continue on {}.",
            _ = ran_on.clone(),
            _ = current
        );
        // Some languages say it after the branch.
        let says = tr!("Branch changed from{}", _ = "\n");
        let (before, after) = says.split_once('\n').unwrap_or((&says, ""));
        let muted = |text: &str| {
            div()
                .flex_none()
                .text_color(theme.muted_foreground)
                .child(text.trim().to_owned())
        };
        let title = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_baseline()
            .gap(dp(6.))
            .line_height(dp(24.))
            .when(!before.trim().is_empty(), |title| {
                title.child(muted(before))
            })
            .child(
                div()
                    .id("mismatch-branch")
                    .min_w_0()
                    .truncate()
                    .font_family(crate::prefs::mono_font())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(ran_on)
                    .tip(tip),
            )
            .when(!after.trim().is_empty(), |title| title.child(muted(after)));
        Some(
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_h(dp(24.))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .w(dp(24.))
                        .child(icon("git-branch", dp(12.), theme.muted_foreground)),
                )
                .child(title)
                .child(div().flex().flex_none().child(restore).child(dismiss)),
        )
    }
}
