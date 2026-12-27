//! The panel's rendering: the tab strip, the crumbs and header actions, the header body (or its
//! condensed row once the Summary scrolls), the tab bar, the Summary and Guide tabs, the menus,
//! and the floating composer.

use std::rc::Rc;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::Textarea;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Window,
    deferred, div, px,
};
use serde_json::Value;

use super::logic::{self, Outcome, Primary};
use super::{ComposerMode, Menu, PrDetail, PrDetailEvent, Tab};
use crate::i18n::t;
use crate::issues::{actor, avatar, label_chip, markdown};
use crate::menu;
use crate::prefs::dp;
use crate::prefs::{mono_font, ui_font};
use crate::session::checkout::Why;
use crate::settings::widgets::{fade, field_bg, focus_ring, shadow_xs};
use crate::theme::{TOPBAR_HEIGHT, Theme, radius};
use crate::ui::{Tipped, icon, popup, theme};

/// The Summary scrolls this far past the header before it condenses (`foldHeight + 32`).
const CONDENSE_AT: f32 = 108. + 32.;

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Outline,
    Primary,
    Ghost,
    GhostMuted,
    DestructiveOutline,
}

/// `Button size="xs"`: 24px, `px-[7px]` inside a 1px border, 12px medium text, 14px icons
/// pulled in by `-mx-0.5`.
pub(crate) fn xs_button(
    id: impl Into<ElementId>,
    icon_name: Option<&'static str>,
    label: Option<SharedString>,
    kind: Kind,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let dark = theme.is_dark();
    let (bg, border, fg, icon_color, hover) = match kind {
        Kind::Outline => (
            Some(field_bg(theme)),
            theme.input,
            theme.foreground,
            theme.muted_foreground,
            if dark {
                fade(theme.input, 0.64)
            } else {
                theme.accent.opacity(0.5)
            },
        ),
        Kind::Primary => (
            Some(theme.primary),
            theme.primary,
            theme.primary_foreground,
            theme.primary_foreground,
            theme.primary.opacity(0.9),
        ),
        Kind::Ghost => (
            None,
            gpui_kit::transparent_black(),
            theme.foreground,
            theme.muted_foreground,
            theme.accent,
        ),
        Kind::GhostMuted => (
            None,
            gpui_kit::transparent_black(),
            theme.muted_foreground,
            theme.muted_foreground,
            theme.accent,
        ),
        Kind::DestructiveOutline => (
            Some(field_bg(theme)),
            theme.input,
            theme.error_foreground,
            theme.error_foreground,
            theme.destructive.opacity(0.04),
        ),
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(dp(6.))
        .h(dp(24.))
        .when(label.is_some(), |b| b.px(dp(7.)))
        .when(label.is_none(), |b| b.w(dp(24.)))
        .rounded(radius())
        .border_1()
        .border_color(border)
        .when_some(bg, Styled::bg)
        .when(
            kind == Kind::Outline || kind == Kind::DestructiveOutline,
            |b| b.shadow(shadow_xs(theme)),
        )
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .children(icon_name.map(|name| icon(name, dp(14.), icon_color).mx(dp(-2.))))
        .children(label)
}

/// `CHECK_STATUS_PRESENTATION`: the glyph and tone per check status.
pub fn check_glyph(status: &str, theme: &Theme) -> (&'static str, Hsla) {
    let muted = theme.muted_foreground.opacity(0.7);
    match status {
        "pending" => ("loader-circle", amber(theme, false)),
        "action-required" => ("circle-dot", amber(theme, true)),
        "success" => ("circle-check", emerald(theme)),
        "failure" => ("circle-x", theme.destructive),
        "cancelled" => ("octagon-x", muted),
        "skipped" => ("circle-slash", muted),
        _ => ("circle-dashed", muted),
    }
}

/// `text-emerald-600 dark:text-emerald-300/90`.
pub fn emerald(theme: &Theme) -> Hsla {
    crate::branch_toolbar::pr_state_glyph("open", theme).1
}

/// `text-amber-600 dark:text-amber-400/90` (`text-amber-500` for a running check).
pub fn amber(theme: &Theme, deep: bool) -> Hsla {
    match (deep, theme.is_dark()) {
        (true, true) => gpui_kit::rgba(0xffb900e6).into(),
        (true, false) => gpui_kit::rgb(0xe17100).into(),
        (false, _) => gpui_kit::rgb(0xfe9a00).into(),
    }
}

/// The outcome's tone (`REVIEW_OUTCOME_PRESENTATION.toneClassName`) and glyph.
pub(super) fn outcome_glyph(outcome: Outcome, theme: &Theme) -> (&'static str, Hsla) {
    match outcome {
        Outcome::Approved => ("circle-check", emerald(theme)),
        Outcome::ChangesRequested => ("circle-x", theme.destructive),
        Outcome::Dismissed => ("circle-dashed", theme.muted_foreground.opacity(0.7)),
    }
}

/// `PullRequestReviewOutcomeBadge`: `Badge size="sm"` in the outcome's variant.
fn outcome_badge(outcome: Outcome, theme: &Theme) -> gpui_kit::Div {
    let dark = theme.is_dark();
    let (bg, fg) = match outcome {
        Outcome::Approved => (gpui_kit::rgb(0x00bc7d).into(), theme.success_foreground),
        Outcome::ChangesRequested => (theme.destructive, theme.error_foreground),
        Outcome::Dismissed => (gpui_kit::transparent_black(), theme.foreground),
    };
    let bg: Hsla = bg;
    let (glyph, _) = outcome_glyph(outcome, theme);
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .h(dp(16.))
        .px(dp(3.))
        .rounded(dp(4.))
        .border_1()
        .border_color(if outcome == Outcome::Dismissed {
            theme.border
        } else {
            gpui_kit::transparent_black()
        })
        .bg(bg.opacity(if dark { 0.16 } else { 0.08 }))
        .text_size(dp(10.))
        .line_height(dp(10.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(icon(glyph, dp(12.), fg))
        .child(outcome.label())
}

/// `PullRequestMetaLine`: segments split by a faded middle dot.
pub(super) fn meta_line(segments: Vec<AnyElement>, theme: &Theme) -> gpui_kit::Div {
    let mut line = div().flex().min_w_0().items_center().gap(dp(6.));
    for (index, segment) in segments.into_iter().enumerate() {
        if index > 0 {
            line = line.child(
                div()
                    .flex_none()
                    .text_color(theme.muted_foreground.opacity(0.5))
                    .child("·"),
            );
        }
        line = line.child(segment);
    }
    line
}

impl PrDetail {
    fn tab_strip(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let (glyph, ink) = self.state_glyph(theme);
        let hover = theme.accent;
        let control = |id: &'static str, name: &'static str, label: &'static str, on: bool| {
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .size(dp(28.))
                .rounded(radius())
                .cursor_pointer()
                .when(on, |b| b.bg(theme.accent))
                .hover(move |style| style.bg(hover))
                .tip(label)
                .child(icon(name, dp(16.), theme.muted_foreground))
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(TOPBAR_HEIGHT)
            .pl_2()
            .pr(dp(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(dp(24.))
                    .px(dp(6.))
                    .rounded(dp(6.))
                    .bg(theme.accent)
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.foreground)
                    .child(div().p(dp(2.)).child(icon(glyph, dp(12.), ink)))
                    .child(format!("#{}", self.reference.number)),
            )
            .child(div().flex_1())
            .child(
                control(
                    "pr-maximize",
                    if self.maximized {
                        "minimize-2"
                    } else {
                        "maximize-2"
                    },
                    if self.maximized {
                        t("Restore panel size")
                    } else {
                        t("Maximize panel")
                    },
                    false,
                )
                .on_click(cx.listener(|_, _, _, cx| cx.emit(PrDetailEvent::ToggleMaximized))),
            )
            .child(
                control("pr-close", "panel-right", t("Toggle right panel"), true)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(PrDetailEvent::Close))),
            )
    }

    pub(crate) fn state_glyph(&self, theme: &Theme) -> (&'static str, Hsla) {
        let shown = self.shown();
        let draft = shown.is_some_and(|d| d["isDraft"].as_bool() == Some(true));
        let state = self.state();
        crate::branch_toolbar::pr_state_glyph(
            if draft && state == "open" {
                "draft"
            } else {
                state
            },
            theme,
        )
    }

    fn number_link(&self, theme: &Theme) -> impl IntoElement {
        let (_, ink) = self.state_glyph(theme);
        let url = self
            .shown()
            .and_then(|d| d["url"].as_str())
            .unwrap_or_default()
            .to_owned();
        div()
            .id("pr-number-link")
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(2.))
            .cursor_pointer()
            .font_weight(FontWeight::MEDIUM)
            .text_color(ink)
            .hover(Styled::underline)
            .tip(tr!("Open on {provider}", provider = "GitHub"))
            .on_click(move |_, _, cx| cx.open_url(&url))
            .child(format!("#{}", self.reference.number))
            .child(icon("external-link", dp(10.), ink))
    }

    /// The crumbs row (`PullRequestDetailCrumbs`) with the header's actions on its right.
    fn crumbs(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self
            .shown()
            .and_then(|d| d["title"].as_str())
            .unwrap_or_default()
            .to_owned();
        let crumbs = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_1()
            .text_xs()
            .line_height(dp(16.))
            .when(!self.condensed, |row| {
                row.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(self.reference.repository.clone()),
                )
                .child(self.number_link(theme))
            })
            .when(self.condensed, |row| {
                row.child(self.number_link(theme)).child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(title),
                )
            });
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(dp(28.))
            .pl_4()
            .pr_4()
            .child(crumbs)
            .children(self.detail.is_some().then(|| self.actions(theme, cx)))
    }

    fn viewer_review(&self) -> Option<bool> {
        let detail = self.detail.as_ref()?;
        if detail["state"].as_str() != Some("open") || detail["isDraft"].as_bool() == Some(true) {
            return None;
        }
        let can_approve = detail["viewerPermissions"]["verdicts"]
            .as_array()
            .is_some_and(|v| v.iter().any(|v| v == "approve"));
        let viewer = detail["viewer"].as_str()?.to_lowercase();
        if !can_approve
            || detail["author"]["login"].as_str().map(str::to_lowercase) == Some(viewer.clone())
        {
            return None;
        }
        let comments = self.activity_comments();
        let commits = self.activity_commits();
        let own = logic::latest_outcomes(comments, commits)
            .into_iter()
            .find(|(actor, _, _)| {
                actor["login"].as_str().map(str::to_lowercase) == Some(viewer.clone())
            });
        Some(matches!(own, Some((_, Outcome::Approved, false))))
    }

    pub(super) fn activity_comments(&self) -> &[Value] {
        self.activity
            .as_ref()
            .and_then(|a| a["comments"].as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(super) fn activity_commits(&self) -> &[Value] {
        self.activity
            .as_ref()
            .and_then(|a| a["commits"].as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn primary(&self, cx: &Context<Self>) -> Option<Primary> {
        let detail = self.detail.as_ref()?;
        let _ = cx;
        logic::primary_control(detail, |a| self.can(a), !self.merge_methods().is_empty())
    }

    fn actions(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let primary = self.primary(cx);
        let method = self
            .selected_merge_method(cx)
            .unwrap_or_else(|| "merge".into());
        let pending = self.pending;
        let emphasized = !matches!(primary, Some(Primary::Merge | Primary::EnableAutoMerge));
        let approve = self.viewer_review().map(|approved| {
            if approved {
                let tone = theme.success_foreground;
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .h(dp(24.))
                    .px(dp(7.))
                    .rounded(radius())
                    .bg(
                        Hsla::from(gpui_kit::rgb(0x00bc7d)).opacity(if theme.is_dark() {
                            0.16
                        } else {
                            0.08
                        }),
                    )
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(tone)
                    .child(icon("check", dp(14.), tone))
                    .child(crate::i18n::meaning(0x4440_97f1_4feb_63c5, "Approved"))
                    .into_any_element()
            } else {
                let armed = self.armed == Some("approve");
                let label = if pending == Some("approve") {
                    t("Approving...")
                } else if armed {
                    t("Confirm approve?")
                } else {
                    crate::i18n::meaning(0x1549_a5d9_6bbb_3b25, "Approve")
                };
                xs_button(
                    "pr-approve",
                    Some("check"),
                    Some(label.into()),
                    if emphasized {
                        Kind::Primary
                    } else {
                        Kind::Outline
                    },
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if this.armed == Some("approve") {
                        this.armed = None;
                        this.approve(cx);
                    } else {
                        this.armed = Some("approve");
                        cx.notify();
                    }
                }))
                .into_any_element()
            }
        });
        let primary_control = primary.map(|primary| match primary {
            Primary::Merge => {
                let armed = self.armed == Some("merge");
                let label = if pending == Some("merge") {
                    t("Merging...").to_owned()
                } else if armed {
                    t("Confirm merge?").to_owned()
                } else {
                    logic::merge_method_label(&method).to_owned()
                };
                xs_button(
                    "pr-merge",
                    Some(if armed { "check" } else { "git-merge" }),
                    Some(label.into()),
                    Kind::Primary,
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| this.confirm_or_arm("merge", cx)))
                .into_any_element()
            }
            Primary::EnableAutoMerge => {
                let armed = self.armed == Some("enable-auto-merge");
                let label = if pending == Some("enable-auto-merge") {
                    t("Enabling...").to_owned()
                } else if armed {
                    t("Confirm auto-merge?").to_owned()
                } else {
                    logic::auto_merge_label(&method).to_owned()
                };
                xs_button(
                    "pr-auto-merge",
                    Some(if armed { "check" } else { "git-merge" }),
                    Some(label.into()),
                    Kind::Primary,
                    theme,
                )
                .on_click(
                    cx.listener(|this, _, _, cx| this.confirm_or_arm("enable-auto-merge", cx)),
                )
                .into_any_element()
            }
            Primary::Ready => xs_button(
                "pr-ready",
                Some("git-pull-request-arrow"),
                Some(t("Ready for review").into()),
                Kind::Primary,
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| this.perform("ready", cx)))
            .into_any_element(),
            Primary::AutoMergeArmed => div()
                .flex()
                .items_center()
                .gap_1()
                .h(dp(24.))
                .px(dp(7.))
                .rounded(radius())
                .bg(
                    Hsla::from(gpui_kit::rgb(0x2b7fff)).opacity(if theme.is_dark() {
                        0.16
                    } else {
                        0.08
                    }),
                )
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.info_foreground)
                .child(icon("git-merge", dp(14.), theme.info_foreground))
                .child(t("Auto-merge"))
                .into_any_element(),
            Primary::Resolve => {
                let checkout = self.session.read(cx).pull_checkout.as_ref();
                let label = if checkout.is_some_and(|(_, why)| *why == Why::Conflicts) {
                    t("Preparing...")
                } else {
                    t("Resolve conflicts")
                };
                let locked = checkout.is_some() || !self.may_resolve(cx);
                xs_button(
                    "pr-resolve-conflicts",
                    Some("triangle-alert"),
                    Some(label.into()),
                    Kind::DestructiveOutline,
                    theme,
                )
                .tip(label)
                .when(locked, |button| button.opacity(0.64).cursor_default())
                .when(!locked, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| this.resolve_conflicts(cx)))
                })
                .into_any_element()
            }
            Primary::Merged | Primary::Closed => {
                let (glyph, ink) = self.state_glyph(theme);
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(dp(24.))
                    .px(dp(7.))
                    .rounded(radius())
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(ink)
                    .child(icon(glyph, dp(14.), ink))
                    .child(if primary == Primary::Merged {
                        t("Merged")
                    } else {
                        crate::i18n::meaning(0xbcdb_d67c_1aa3_3eca, "Closed")
                    })
                    .into_any_element()
            }
        });
        let checkout_open = self.menu == Some(Menu::Checkout);
        let actions_open = self.menu == Some(Menu::Actions);
        let preparing = self.session.read(cx).pull_checkout.as_ref();
        let locked = preparing.is_some();
        let bare = preparing.is_some_and(|(_, why)| matches!(why, Why::Worktree | Why::Local));
        let label = if bare {
            t("Checking out...")
        } else {
            t("Check out")
        };
        let checkout = div()
            .relative()
            .flex_none()
            .child(
                xs_button(
                    "pr-checkout",
                    Some("git-branch"),
                    Some(label.into()),
                    Kind::Outline,
                    theme,
                )
                .when(locked, |b| b.opacity(0.64).cursor_default())
                .when(checkout_open, |b| b.bg(theme.accent))
                .child(icon("chevron-down", dp(14.), theme.muted_foreground).mx(dp(-2.)))
                .tip(t("Check out this pull request"))
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.over_trigger = *hovered;
                    cx.notify();
                }))
                .when(!locked, |button| {
                    button.on_click(
                        cx.listener(|this, _, _, cx| this.toggle_menu(Menu::Checkout, cx)),
                    )
                }),
            )
            .children(checkout_open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .top(dp(28.))
                        .right_0()
                        .child(self.checkout_menu(theme, cx)),
                )
                .with_priority(1)
            }));
        let more = div()
            .relative()
            .flex_none()
            .child(
                div()
                    .id("pr-more")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(24.))
                    .rounded(radius())
                    .cursor_pointer()
                    .when(actions_open, |b| b.bg(theme.accent))
                    .hover({
                        let hover = theme.accent;
                        move |style| style.bg(hover)
                    })
                    .tip(t("More pull request actions"))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        this.over_trigger = *hovered;
                        cx.notify();
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_menu(Menu::Actions, cx);
                    }))
                    .child(icon("ellipsis", dp(16.), theme.muted_foreground)),
            )
            .children(actions_open.then(|| {
                deferred(
                    div()
                        .absolute()
                        .top(dp(28.))
                        .right_0()
                        .child(self.actions_menu(theme, cx)),
                )
                .with_priority(1)
            }));
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .children(approve)
            .children(primary_control)
            // `context === "page"`: a thread's own pull request is already checked out there.
            .when(!self.in_thread_context(cx), |row| row.child(checkout))
            .child(more)
            .into_any_element()
    }

    fn menu_surface(
        &self,
        id: &'static str,
        cx: &mut Context<Self>,
        theme: &Theme,
    ) -> menu::Surface {
        menu::surface(theme)
            .id(id)
            .on_escape(cx.listener(|this, (), _, cx| {
                this.menu = None;
                this.armed = None;
                cx.notify();
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_trigger {
                    this.menu = None;
                    this.armed = None;
                    cx.notify();
                }
            }))
            .p_1()
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.foreground)
    }

    fn checkout_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let locks = &self.machine(cx).grants;
        let write = !locks.deny("source-control:write");
        let operate = !locks.deny("orchestration:operate");
        let rows = [
            (
                Why::Worktree,
                "git-branch",
                t("In a separate worktree"),
                t("Its own folder and thread. Nothing you have open moves."),
                write && operate,
            ),
            (
                Why::Local,
                "folder-git-2",
                t("In this repository"),
                t("Switches the branch you are working in."),
                write,
            ),
        ];
        let rows = rows.map(|(why, glyph, title, hint, allowed)| {
            let row = div()
                .id(title)
                .flex()
                .items_start()
                .gap_2()
                .min_h(dp(28.))
                .px_2()
                .py_1()
                .rounded(dp(4.))
                .child(
                    icon(glyph, dp(14.), theme.muted_foreground)
                        .mt(dp(3.))
                        .mx(dp(-2.)),
                )
                .child(
                    div().flex().flex_col().child(title).child(
                        div()
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(theme.muted_foreground)
                            .child(hint),
                    ),
                );
            if !allowed {
                return row.opacity(0.64).into_any_element();
            }
            let hover = theme.accent;
            menu::reachable(
                row.cursor_pointer().hover(move |style| style.bg(hover)),
                SharedString::from(title),
                hover,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.menu = None;
                this.check_out(why, None, cx);
                cx.notify();
            }))
            .into_any_element()
        });
        self.menu_surface("pr-checkout-menu", cx, theme)
            .children(rows)
            .into_any_element()
    }

    fn actions_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let Some(detail) = self.detail.clone() else {
            return div().into_any_element();
        };
        let separator = || div().mx_2().my_1().h(px(1.)).bg(theme.border);
        let item = |id: &'static str,
                    icon_name: &'static str,
                    label: SharedString,
                    tone: Option<Hsla>| {
            let hover = theme.accent;
            let fg = tone.unwrap_or(theme.foreground);
            let row = div()
                .id(id)
                .flex()
                .items_center()
                .gap_2()
                .min_h(dp(28.))
                .px_2()
                .py_1()
                .rounded(dp(4.))
                .cursor_pointer()
                .text_color(fg)
                .hover(move |style| style.bg(hover))
                .child(icon(icon_name, dp(14.), tone.unwrap_or(theme.muted_foreground)).mx(dp(-2.)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_nowrap()
                        .child(label.clone()),
                );
            menu::reachable(row, label, hover)
        };
        let shortcut = |keys: &str| {
            div()
                .ml_auto()
                .pl_4()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.secondary_label)
                .child(keys.to_owned())
        };
        let mut rows: Vec<AnyElement> = vec![
            item("pr-menu-link", "link-2", t("Link to thread").into(), None)
                .on_click(cx.listener(|this, _, window, cx| this.open_picker(window, cx)))
                .into_any_element(),
            item("pr-menu-refresh", "refresh-cw", t("Refresh").into(), None)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.menu = None;
                    this.load(true, cx);
                }))
                .into_any_element(),
        ];
        if self.guides_enabled {
            let written = self.guide.as_ref().is_some_and(|g| !g["guide"].is_null());
            rows.push(
                item(
                    "pr-menu-guide",
                    "scroll-text",
                    if written {
                        t("Rewrite guide")
                    } else {
                        t("Write guide")
                    }
                    .into(),
                    None,
                )
                .on_click(cx.listener(|this, _, _, cx| this.write_guide(cx)))
                .into_any_element(),
            );
        }
        if let Some(link) = self.thread_link(cx) {
            let watching = link["watching"].as_bool() == Some(true);
            rows.push(
                item(
                    "pr-menu-watch",
                    if watching { "eye-off" } else { "eye" },
                    if watching {
                        t("Stop watching")
                    } else {
                        t("Watch for changes")
                    }
                    .into(),
                    None,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_watching(!watching, cx)))
                .into_any_element(),
            );
        }
        let open = detail["state"].as_str() == Some("open");
        let draft = detail["isDraft"].as_bool() == Some(true);
        let draft_toggle = open && self.can(if draft { "ready" } else { "draft" });
        let methods = self.merge_methods();
        let merge_methods = open && self.can("merge") && methods.len() > 1;
        let mut group: Vec<AnyElement> = Vec::new();
        if draft_toggle {
            group.push(
                item(
                    "pr-menu-draft",
                    if draft {
                        "git-pull-request-arrow"
                    } else {
                        "git-pull-request-draft"
                    },
                    if draft {
                        t("Ready for review")
                    } else {
                        t("Convert to draft")
                    }
                    .into(),
                    None,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.perform(if draft { "ready" } else { "draft" }, cx);
                }))
                .into_any_element(),
            );
        }
        if merge_methods {
            if draft_toggle {
                group.push(separator().into_any_element());
            }
            let selected = self.selected_merge_method(cx);
            for method in methods {
                let checked = selected.as_deref() == Some(method.as_str());
                let label = logic::merge_method_label(&method);
                let hover = theme.accent;
                let row = div()
                    .id(ElementId::Name(format!("pr-menu-method-{method}").into()))
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_h(dp(28.))
                    .px_2()
                    .py_1()
                    .rounded(dp(4.))
                    .cursor_pointer()
                    .when(checked, |row| row.bg(theme.foreground.opacity(0.08)))
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.merge_method = Some(method.clone());
                        this.menu = None;
                        cx.notify();
                    }))
                    .child(icon("git-merge", dp(14.), theme.muted_foreground).mx(dp(-2.)))
                    .child(label);
                group.push(menu::reachable(row, label, hover).into_any_element());
            }
        }
        if !group.is_empty() {
            rows.push(separator().into_any_element());
            rows.extend(group);
        }
        rows.push(separator().into_any_element());
        let url = detail["url"].as_str().unwrap_or_default().to_owned();
        let open_url = url.clone();
        rows.push(
            item(
                "pr-menu-open",
                "arrow-up-right",
                tr!("Open on {provider}", provider = "GitHub").into(),
                None,
            )
            .on_click(cx.listener(move |this, _, _, cx| this.open_url(&open_url, cx)))
            .into_any_element(),
        );
        rows.push(
            item("pr-menu-copy-link", "link-2", t("Copy link").into(), None)
                .children(
                    crate::keybindings::shortcut("thread.copyReference", "mod+shift+c", cx)
                        .map(|spec| shortcut(&crate::keybindings::label(&spec))),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.copy(url.clone(), cx)))
                .into_any_element(),
        );
        rows.push(
            item(
                "pr-menu-copy-number",
                "copy",
                t("Copy PR number").into(),
                None,
            )
            .children(
                crate::keybindings::shortcut("pullRequest.copyNumber", "mod+shift+k", cx)
                    .map(|spec| shortcut(&crate::keybindings::label(&spec))),
            )
            .on_click(cx.listener(|this, _, _, cx| this.copy_number(cx)))
            .into_any_element(),
        );
        let state = detail["state"].as_str().unwrap_or("open");
        if state == "open" && self.can("close") {
            let armed = self.armed == Some("close");
            rows.push(separator().into_any_element());
            rows.push(
                item(
                    "pr-menu-close",
                    "git-pull-request-closed",
                    if armed {
                        t("Confirm close?")
                    } else {
                        t("Close pull request")
                    }
                    .into(),
                    Some(theme.error_foreground),
                )
                .on_click(cx.listener(|this, _, _, cx| this.confirm_or_arm("close", cx)))
                .into_any_element(),
            );
        } else if state == "closed" && self.can("reopen") {
            rows.push(separator().into_any_element());
            rows.push(
                item(
                    "pr-menu-reopen",
                    "git-pull-request-arrow",
                    t("Reopen pull request").into(),
                    None,
                )
                .on_click(cx.listener(|this, _, _, cx| this.perform("reopen", cx)))
                .into_any_element(),
            );
        }
        self.menu_surface("pr-actions-menu", cx, theme)
            .min_w(dp(220.))
            .children(rows)
            .into_any_element()
    }

    /// `PullRequestDetailHeaderBody`, or its condensed row.
    /// `PullRequestCopyableCode`.
    fn copyable(
        &self,
        id: &'static str,
        code: String,
        label: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let copied = (self.copied.as_ref()).is_some_and(|(shown, _)| *shown == id);
        let (hover, ink) = (theme.accent.opacity(0.45), theme.foreground);
        div()
            .id(id)
            .relative()
            .px_1()
            .py(dp(2.))
            .rounded(dp(4.))
            .font_family(mono_font())
            .cursor_pointer()
            .hover(move |style| style.bg(hover).text_color(ink))
            .tip_code(format!(
                "{}: {code}",
                if copied { t("Copied") } else { label }
            ))
            .child(
                div()
                    .truncate()
                    .when(copied, |code| code.opacity(0.))
                    .child(code.clone()),
            )
            .when(copied, |button| {
                button.child(
                    div()
                        .absolute()
                        .inset_0()
                        .py(dp(2.))
                        .text_center()
                        .child(t("Copied")),
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| this.copy_code(id, code.clone(), cx)))
    }

    fn header_body(
        &self,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let author = detail["author"]["login"]
            .as_str()
            .unwrap_or("ghost")
            .to_owned();
        let updated = detail["updatedAt"]
            .as_str()
            .map(|at| crate::time::relative_ago(at, now))
            .unwrap_or_default();
        let base = detail["baseBranch"].as_str().unwrap_or_default().to_owned();
        let head = detail["headBranch"].as_str().unwrap_or_default().to_owned();
        let files = detail["changedFiles"].as_u64().unwrap_or(0);
        let additions = detail["additions"].as_u64().unwrap_or(0);
        let deletions = detail["deletions"].as_u64().unwrap_or(0);
        let addition = crate::diff::view::addition_foreground(theme);
        let deletion = crate::diff::view::deletion_foreground(theme);
        // `PullRequestChangeBreakdownStat` shows nothing for an empty diff.
        let stat = |size: f32| {
            div()
                .flex()
                .flex_none()
                .gap_1()
                .font_family(mono_font())
                .text_size(dp(size))
                .line_height(dp(16.))
                .when(additions > 0 || deletions > 0, |stat| {
                    stat.child(div().text_color(addition).child(format!("+{additions}")))
                        .child(div().text_color(deletion).child(format!("-{deletions}")))
                })
        };
        if self.condensed {
            let faint = theme.muted_foreground.opacity(0.65);
            return div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .px_4()
                .pt_1()
                .pb_2()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(dp(6.))
                        .child(avatar(&author, 16., theme))
                        .child(updated),
                )
                .child(
                    div()
                        .flex_none()
                        .w(px(1.))
                        .h(dp(12.))
                        .bg(theme.border.opacity(0.7)),
                )
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(dp(6.))
                        .font_family(mono_font())
                        .text_size(dp(11.))
                        .text_color(faint)
                        .child(icon("layers", dp(12.), faint))
                        .child(div().flex_none().child(base))
                        .child(icon("arrow-left", dp(12.), faint).opacity(0.6))
                        .child(div().min_w_0().truncate().child(head)),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .text_size(dp(11.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(icon("file-diff", dp(12.), theme.muted_foreground))
                                .child(files.to_string()),
                        )
                        .child(stat(11.)),
                )
                .into_any_element();
        }
        let checkout = format!("gh pr checkout {}", self.reference.number);
        let faint = theme.muted_foreground.opacity(0.7);
        div()
            .mt_1()
            .px_4()
            .pb_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_h(dp(24.))
                    .text_base()
                    .line_height(dp(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(detail["title"].as_str().unwrap_or_default().to_owned()),
            )
            .child(
                div()
                    .mt_2()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .h(dp(20.))
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(meta_line(
                        vec![
                            actor(&author, theme).into_any_element(),
                            div()
                                .flex_none()
                                .child(tr!("updated {}", _ = updated))
                                .into_any_element(),
                        ],
                        theme,
                    ))
                    .child(
                        self.copyable(
                            "pr-checkout-command",
                            checkout,
                            t("Copy checkout command"),
                            theme,
                            cx,
                        )
                        .ml_auto()
                        .flex_none(),
                    ),
            )
            .child(
                div()
                    .mt_4()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .h(dp(20.))
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap(dp(6.))
                            .font_family(mono_font())
                            .text_color(faint)
                            .child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .items_center()
                                    .gap_1()
                                    .child(icon("layers", dp(14.), faint))
                                    .child(base),
                            )
                            .child(icon("arrow-left", dp(14.), faint).opacity(0.6))
                            .child(
                                self.copyable(
                                    "pr-head-branch",
                                    head,
                                    t("Copy pull request branch"),
                                    theme,
                                    cx,
                                )
                                .min_w_0(),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .min_w(dp(64.))
                                    .justify_end()
                                    .items_center()
                                    .gap(dp(6.))
                                    .child(icon("file-diff", dp(14.), theme.muted_foreground))
                                    .child(crate::i18n::counted(
                                        usize::try_from(files).unwrap_or(usize::MAX),
                                        "{n} file",
                                        "{n} files",
                                    )),
                            )
                            .child(stat(12.)),
                    ),
            )
            .into_any_element()
    }

    /// `PullRequestDetailTabBar` with the tab's status on the right.
    fn tab_bar(&self, detail: &Value, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tabs = vec![Tab::Summary];
        if self.guides_enabled {
            tabs.push(Tab::Guide);
        }
        tabs.extend([Tab::Timeline, Tab::Code]);
        let toggles = tabs.into_iter().map(|tab| {
            let active = self.tab == tab;
            let hover = theme.foreground;
            div()
                .id(ElementId::Name(format!("pr-tab-{}", tab.label()).into()))
                .flex()
                .items_center()
                .h(dp(24.))
                .px(dp(11.))
                .rounded(dp(6.))
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .when(active, |t| {
                    t.bg(crate::diff::header::segmented_active(theme))
                        .text_color(theme.foreground)
                        .shadow(shadow_xs(theme))
                })
                .when(!active, |t| {
                    t.text_color(theme.muted_foreground)
                        .hover(move |style| style.text_color(hover))
                })
                .on_click(cx.listener(move |this, _, window, cx| this.select_tab(tab, window, cx)))
                .child(tab.label())
        });
        let toggles: Vec<_> = toggles.collect();
        let status = match self.tab {
            Tab::Summary => {
                let checks = detail["checks"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut state = logic::checks_state(checks);
                if state != Some("failing")
                    && checks.iter().any(|c| c["status"] == "action-required")
                {
                    state = Some("pending");
                }
                let (glyph, tone) = match state {
                    Some("failing") => ("circle-x", theme.destructive),
                    Some("pending") => ("circle-dot", amber(theme, true)),
                    Some(_) => ("circle-check", emerald(theme)),
                    None => ("circle-dot", theme.muted_foreground),
                };
                div()
                    .id("pr-checks-line")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .justify_end()
                    .items_center()
                    .gap(dp(6.))
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.checks_open = true;
                        this.select_tab(Tab::Summary, window, cx);
                    }))
                    .child(icon(glyph, dp(14.), tone))
                    .child(div().truncate().child(logic::checks_summary(checks)))
                    .into_any_element()
            }
            Tab::Timeline => self.timeline_meta(theme, cx),
            _ => div().into_any_element(),
        };
        div()
            .flex()
            .flex_none()
            .min_w_0()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(dp(2.))
                    .p(dp(2.))
                    .rounded(radius())
                    .bg(crate::diff::header::segmented_track(theme))
                    .children(toggles),
            )
            .child(status)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn section_heading(
        &self,
        id: &'static str,
        title: String,
        open: bool,
        theme: &Theme,
        toggle: fn(&mut Self),
        actions: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let hover = theme.foreground;
        div()
            .flex()
            .w_full()
            .items_center()
            .bg(theme.background)
            .pr_4()
            .child(
                div()
                    .id(id)
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap(dp(6.))
                    .px_4()
                    .py_3()
                    .cursor_pointer()
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .hover(move |style| style.text_color(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        toggle(this);
                        cx.notify();
                    }))
                    .child(title)
                    .child(icon(
                        if open {
                            "chevron-down"
                        } else {
                            "chevron-right"
                        },
                        dp(14.),
                        theme.muted_foreground.opacity(0.6),
                    )),
            )
            .children(actions)
    }

    fn summary(
        &self,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let comments = self.activity_comments();
        let commits = self.activity_commits();
        let outcomes = logic::latest_outcomes(comments, commits);
        let key = |actor: &Value| actor["login"].as_str().unwrap_or_default().to_lowercase();
        let mut reviewers: Vec<(Value, Option<(Outcome, bool)>)> = detail["reviewers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|actor| {
                let outcome = outcomes
                    .iter()
                    .find(|(a, _, _)| key(a) == key(actor))
                    .map(|(_, o, stale)| (*o, *stale));
                (actor.clone(), outcome)
            })
            .collect();
        for (actor, outcome, stale) in &outcomes {
            if !reviewers.iter().any(|(a, _)| key(a) == key(actor)) {
                reviewers.push((actor.clone(), Some((*outcome, *stale))));
            }
        }
        let meta_row = |icon_name: &'static str, label: &'static str, value: AnyElement| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_h(dp(24.))
                .text_xs()
                .line_height(dp(16.))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .w(dp(96.))
                        .items_center()
                        .gap(dp(6.))
                        .text_color(theme.muted_foreground)
                        .child(icon(icon_name, dp(14.), theme.muted_foreground))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme.foreground)
                        .child(value),
                )
        };
        let reviewer_avatars =
            div()
                .flex()
                .items_center()
                .children(
                    reviewers
                        .iter()
                        .enumerate()
                        .map(|(index, (actor, outcome))| {
                            let login = actor["login"].as_str().unwrap_or("ghost").to_owned();
                            let ring = outcome.map(|(outcome, stale)| {
                                let (_, tone) = match outcome {
                                    Outcome::Approved => (
                                        "",
                                        Hsla::from(gpui_kit::rgb(if theme.is_dark() {
                                            0x00d492
                                        } else {
                                            0x00bc7d
                                        })),
                                    ),
                                    Outcome::ChangesRequested => ("", theme.destructive),
                                    Outcome::Dismissed => ("", theme.muted_foreground.opacity(0.6)),
                                };
                                if stale {
                                    crate::issues::mix_srgb(tone, theme.background, 0.35)
                                } else {
                                    tone
                                }
                            });
                            let label = match outcome {
                                Some((outcome, _)) => format!("{login}: {}", outcome.label()),
                                None => login.clone(),
                            };
                            div()
                                .id(ElementId::Name(format!("pr-reviewer-{index}").into()))
                                .relative()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(dp(20.))
                                .rounded_full()
                                .when(index > 0, |a| a.ml(dp(-6.)))
                                .when_some(ring, Styled::bg)
                                .tip(label)
                                .child(avatar(&login, 16., theme).bg(
                                    crate::settings::widgets::over(theme.muted, theme.background),
                                ))
                                .children(outcome.map(|(outcome, stale)| {
                                    let fill = ring.unwrap_or(theme.muted_foreground);
                                    let glyph = match outcome {
                                        Outcome::Approved => "check",
                                        Outcome::ChangesRequested => "x",
                                        Outcome::Dismissed => "circle-dashed",
                                    };
                                    div()
                                        .absolute()
                                        .right(dp(-2.))
                                        .bottom(dp(-2.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(dp(12.))
                                        .rounded_full()
                                        .bg(fill)
                                        .when(stale, |b| b.opacity(0.5))
                                        .child(icon(glyph, dp(8.), theme.background))
                                }))
                        }),
                );
        let labels = detail["labels"].as_array().cloned().unwrap_or_default();
        let meta = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(meta_row(
                "users",
                t("Reviewers"),
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(dp(6.))
                    .when(reviewers.is_empty(), |row| {
                        row.child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(crate::i18n::meaning(0xeba7_9691_ca07_4ef8, "None")),
                        )
                    })
                    .when(!reviewers.is_empty(), |row| row.child(reviewer_avatars))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(dp(20.))
                            .child(icon("user-plus", dp(14.), theme.muted_foreground)),
                    )
                    .into_any_element(),
            ))
            .when(
                !labels.is_empty() || detail["capabilities"]["labels"] == true,
                |meta| {
                    meta.child(meta_row(
                        "tag",
                        t("Labels"),
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1()
                            .when(labels.is_empty(), |row| {
                                row.child(
                                    div()
                                        .text_color(theme.muted_foreground)
                                        .child(crate::i18n::meaning(0xeba7_9691_ca07_4ef8, "None")),
                                )
                            })
                            .children(
                                labels
                                    .iter()
                                    .filter_map(|label| label_chip(label, true, theme)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(dp(20.))
                                    .child(icon("tag", dp(14.), theme.muted_foreground)),
                            )
                            .into_any_element(),
                    ))
                },
            );
        let body = detail["body"].as_str().unwrap_or_default().to_owned();
        let description = div()
            .child(self.section_heading(
                "pr-description",
                t("Description").into(),
                self.description_open,
                theme,
                |this| this.description_open = !this.description_open,
                None,
                cx,
            ))
            .when(self.description_open, |section| {
                section.child(div().px_4().pb_4().child(if body.trim().is_empty() {
                    div()
                        .text_sm()
                        .italic()
                        .text_color(theme.foreground.opacity(0.9))
                        .child(t("_No description provided._").trim_matches('_'))
                        .into_any_element()
                } else {
                    markdown("pr-body", &body, theme)
                }))
            });
        let checks = detail["checks"].as_array().cloned().unwrap_or_default();
        let checks_section =
            div()
                .child(self.section_heading(
                    "pr-checks",
                    crate::i18n::meaning(0xc4fb_cbd6_1e1e_6c38, "Checks").into(),
                    self.checks_open,
                    theme,
                    |this| this.checks_open = !this.checks_open,
                    None,
                    cx,
                ))
                .when(self.checks_open, |section| {
                    section.child(div().px_4().pb_4().map(|list| {
                        if checks.is_empty() {
                            return list.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(t("No checks reported.")),
                            );
                        }
                        list.children(checks.iter().enumerate().map(|(index, check)| {
                            let (glyph, tone) =
                                check_glyph(check["status"].as_str().unwrap_or_default(), theme);
                            let url = check["url"].as_str().map(str::to_owned);
                            let hover = theme.accent.opacity(0.6);
                            div()
                                .id(("pr-check", index))
                                .flex()
                                .items_start()
                                .gap_2()
                                .px_2()
                                .py_2()
                                .rounded(dp(6.))
                                .text_xs()
                                .line_height(dp(20.))
                                .hover(move |style| style.bg(hover))
                                .when_some(url, |row, url| {
                                    row.cursor_pointer()
                                        .on_click(move |_, _, cx| cx.open_url(&url))
                                })
                                .child(icon(glyph, dp(14.), tone).mt(dp(3.)))
                                .child(
                                    div().flex_1().min_w_0().text_color(theme.foreground).child(
                                        check["name"].as_str().unwrap_or_default().to_owned(),
                                    ),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .pr_1()
                                        .text_color(theme.muted_foreground)
                                        .child(logic::check_label(check)),
                                )
                        }))
                    }))
                });
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .pt(dp(10.))
                    .px_4()
                    .pb_1()
                    .child(meta)
                    .child(self.runs_about.clone()),
            )
            .child(description)
            .child(checks_section)
            .child(self.comments_section(detail, theme, now, cx))
            .into_any_element()
    }

    fn comments_section(
        &self,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let comments = self.activity_comments();
        let threads = self
            .activity
            .as_ref()
            .and_then(|a| a["reviewThreads"].as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let items = logic::conversation_items(comments, threads);
        let filtered = logic::filter_items(&items, self.show_bots, self.show_resolved);
        let total: usize = items.iter().map(|item| item.comments().count()).sum();
        let shown: usize = filtered.iter().map(|item| item.comments().count()).sum();
        let hidden = total - shown;
        let count = self
            .activity
            .as_ref()
            .and_then(|a| a["commentCount"].as_u64())
            .unwrap_or(total as u64);
        let filter_open = self.menu == Some(Menu::CommentFilter);
        let filter = div()
            .relative()
            .child(
                xs_button(
                    "pr-comment-filter",
                    Some("list-filter"),
                    Some(if hidden > 0 {
                        tr!("{hidden} hidden", hidden).into()
                    } else {
                        crate::i18n::meaning(0x9ba4_36da_b2b1_d109, "Filter").into()
                    }),
                    Kind::GhostMuted,
                    theme,
                )
                .gap_1()
                .when(filter_open, |b| b.bg(theme.accent))
                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                    this.over_trigger = *hovered;
                    cx.notify();
                }))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_menu(Menu::CommentFilter, cx);
                })),
            )
            .children(filter_open.then(|| {
                let check_row =
                    |id: &'static str, label: &'static str, checked: bool, flip: fn(&mut Self)| {
                        let hover = theme.accent;
                        let row = div()
                            .id(id)
                            .flex()
                            .items_center()
                            .gap_2()
                            .min_h(dp(28.))
                            .pl_2()
                            .pr_4()
                            .rounded(dp(4.))
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                flip(this);
                                cx.notify();
                            }))
                            .child(div().flex().w(dp(16.)).children(
                                checked.then(|| icon("check", dp(14.), theme.foreground)),
                            ))
                            .child(label);
                        menu::reachable(row, label, hover)
                    };
                let bots = check_row(
                    "pr-filter-bots",
                    t("Bot comments"),
                    self.show_bots,
                    |this| {
                        this.show_bots = !this.show_bots;
                    },
                );
                let resolved = check_row(
                    "pr-filter-resolved",
                    t("Resolved or dismissed"),
                    self.show_resolved,
                    |this| this.show_resolved = !this.show_resolved,
                );
                deferred(
                    div().absolute().top(dp(28.)).right_0().child(
                        self.menu_surface("pr-filter-menu", cx, theme)
                            .min_w(dp(200.))
                            .child(
                                div()
                                    .px_2()
                                    .py(dp(6.))
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child(t("Show")),
                            )
                            .child(bots)
                            .child(resolved),
                    ),
                )
                .with_priority(1)
            }));
        let order = xs_button(
            "pr-comment-order",
            Some("arrow-down-up"),
            Some(
                if self.newest_first {
                    t("Newest first")
                } else {
                    t("Oldest first")
                }
                .into(),
            ),
            Kind::GhostMuted,
            theme,
        )
        .gap_1()
        .on_click(cx.listener(|this, _, _, cx| {
            this.newest_first = !this.newest_first;
            cx.notify();
        }));
        let actions = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .child(filter)
            .child(order)
            .into_any_element();
        let mut ordered = filtered;
        if self.newest_first {
            ordered.reverse();
        }
        let body: AnyElement = if self.activity.is_none() && self.activity_error.is_none() {
            div()
                .py_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Loading comments…")
                .into_any_element()
        } else if let Some(error) = &self.activity_error {
            div()
                .py_2()
                .text_xs()
                .text_color(theme.error_foreground)
                .child(error.clone())
                .into_any_element()
        } else if items.is_empty() {
            div()
                .py_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(t("No comments yet."))
                .into_any_element()
        } else if ordered.is_empty() {
            div()
                .py_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(if hidden == 1 {
                    t("The only comment is hidden by the filter.").to_owned()
                } else {
                    tr!(
                        "All {count} comments are hidden by the filter.",
                        count = hidden
                    )
                })
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .children(
                    ordered
                        .iter()
                        .map(|item| self.comment_item(item, detail, theme, now, cx)),
                )
                .into_any_element()
        };
        div()
            .child(self.section_heading(
                "pr-comments",
                tr!("Comments ({count})", count),
                self.comments_open,
                theme,
                |this| this.comments_open = !this.comments_open,
                Some(actions),
                cx,
            ))
            .when(self.comments_open, |section| {
                section.child(div().px_4().pb_4().child(body))
            })
            .into_any_element()
    }

    fn comment_identity(&self, comment: &Value, theme: &Theme, now: i64) -> impl IntoElement {
        let login = comment["author"]["login"]
            .as_str()
            .unwrap_or("ghost")
            .to_owned();
        let at = comment["createdAt"].as_str().unwrap_or_default();
        let url = comment["url"].as_str().map(str::to_owned);
        let hover = theme.foreground;
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_2()
            .text_xs()
            .line_height(dp(16.))
            .child(actor(&login, theme))
            .child(
                div()
                    .id(ElementId::Name(
                        format!("pr-comment-time-{}", comment["id"]).into(),
                    ))
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .when_some(url, |time, url| {
                        time.cursor_pointer()
                            .hover(move |style| style.text_color(hover).underline())
                            .tip(t("Open comment on host"))
                            .on_click(move |_, _, cx| cx.open_url(&url))
                    })
                    .child(crate::time::relative_ago(at, now)),
            )
    }

    pub(super) fn reaction_bar(
        &self,
        comment: &Value,
        detail: &Value,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let id = comment["id"].as_str().unwrap_or_default().to_owned();
        let can_react = detail["capabilities"]["reactions"] == true;
        let open = self.reacting.as_deref() == Some(id.as_str());
        let subject = id.clone();
        crate::reactions::bar(
            &format!("pr-react-{id}"),
            &comment["reactions"],
            can_react,
            open,
            theme,
            cx,
            |this: &mut Self, open, cx| {
                this.reacting = open.map(|key| key.trim_start_matches("pr-react-").to_owned());
                cx.notify();
            },
            Rc::new(move |this: &mut Self, content, reacted, cx| {
                this.set_reaction(Some(subject.clone()), content, reacted, cx);
            }),
        )
    }

    fn comment_item(
        &self,
        item: &logic::Item,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let comment = &item.root;
        let thread = item.thread.as_ref();
        let body = logic::visible_body(comment["body"].as_str().unwrap_or_default());
        let path = thread
            .and_then(|t| t["path"].as_str())
            .or(comment["path"].as_str())
            .map(|path| match thread.and_then(|t| t["line"].as_u64()) {
                Some(line) => format!("{path}:{line}"),
                None => path.to_owned(),
            });
        let outdated = thread.is_some_and(|t| t["isOutdated"] == true);
        let resolve = thread.and_then(|thread| {
            let can_resolve = detail["capabilities"]["review"]["resolve"] == true
                && detail["viewerPermissions"]["resolve"] != false
                && thread["canResolve"] != false;
            can_resolve.then(|| {
                let id = thread["id"].as_str().unwrap_or_default().to_owned();
                let resolved = thread["isResolved"] == true;
                let busy = self.resolving.as_deref() == Some(id.as_str());
                xs_button(
                    ElementId::Name(format!("pr-resolve-{id}").into()),
                    None,
                    Some(
                        if resolved {
                            t("Unresolve")
                        } else {
                            t("Resolve")
                        }
                        .into(),
                    ),
                    Kind::Ghost,
                    theme,
                )
                .when(busy, |b| b.opacity(0.64))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_resolution(id.clone(), !resolved, cx);
                }))
                .into_any_element()
            })
        });
        let location = path.map(|path| {
            div().px_3().child(
                div()
                    .mt_2()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(mono_font())
                            .child(path),
                    )
                    .when(outdated, |row| {
                        row.child(div().flex_none().child(t("Outdated")))
                    }),
            )
        });
        if item.finished() {
            let key = format!("summary:{}", item.id);
            let open = self.expanded.contains(&key);
            let reply_count = item.replies.len();
            let label = if thread.is_some_and(|t| t["isResolved"] == true) {
                crate::i18n::meaning(0x3781_9cf9_b549_b56b, "Resolved")
            } else {
                t("Review dismissed")
            };
            let hover = theme.muted;
            let toggle_key = key.clone();
            return div()
                .rounded(radius())
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .child(
                    div()
                        .p_3()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(self.comment_identity(comment, theme, now))
                                .when(reply_count > 0, |row| {
                                    row.child(
                                        div()
                                            .flex_none()
                                            .py_1()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(crate::i18n::counted(
                                                reply_count,
                                                "{n} reply",
                                                "{n} replies",
                                            )),
                                    )
                                })
                                .when(open, |row| row.children(resolve))
                                .child(
                                    div()
                                        .id(ElementId::Name(
                                            format!("pr-finished-{}", item.id).into(),
                                        ))
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .gap(dp(6.))
                                        .px_2()
                                        .py_1()
                                        .rounded(dp(6.))
                                        .text_xs()
                                        .line_height(dp(16.))
                                        .text_color(theme.muted_foreground)
                                        .cursor_pointer()
                                        .hover(move |style| style.bg(hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if !this.expanded.remove(&toggle_key) {
                                                this.expanded.insert(toggle_key.clone());
                                            }
                                            cx.notify();
                                        }))
                                        .child(label)
                                        .child(icon(
                                            if open { "chevron-up" } else { "chevron-down" },
                                            dp(14.),
                                            theme.muted_foreground,
                                        )),
                                )
                                .children(self.reaction_bar(comment, detail, theme, cx)),
                        )
                        .children(location)
                        .when(!open, |card| {
                            card.children(body.clone().map(|body| {
                                div()
                                    .mt_2()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(body.lines().next().unwrap_or_default().to_owned())
                            }))
                        }),
                )
                .when(open, |card| {
                    card.child(
                        div()
                            .px_3()
                            .pb_3()
                            .children(body.map(|body| {
                                div().mt_2().child(markdown(
                                    ElementId::Name(format!("pr-finished-body-{}", item.id).into()),
                                    &body,
                                    theme,
                                ))
                            }))
                            .when(!item.replies.is_empty(), |panel| {
                                panel.child(
                                    div()
                                        .mt_3()
                                        .child(self.replies(item, detail, theme, now, cx)),
                                )
                            }),
                    )
                })
                .into_any_element();
        }
        let card = self.comment_card(
            comment,
            thread,
            false,
            resolve,
            location.map(IntoElement::into_any_element),
            detail,
            theme,
            now,
            cx,
        );
        if item.replies.is_empty() {
            return card;
        }
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(card)
            .child(self.replies(item, detail, theme, now, cx))
            .into_any_element()
    }

    fn replies(
        &self,
        item: &logic::Item,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .ml_4()
            .pl_3()
            .border_l_2()
            .border_color(theme.border.opacity(0.6))
            .flex()
            .flex_col()
            .gap_2()
            .children(item.replies.iter().map(|reply| {
                self.comment_card(reply, None, true, None, None, detail, theme, now, cx)
            }))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn comment_card(
        &self,
        comment: &Value,
        thread: Option<&Value>,
        reply: bool,
        resolve: Option<AnyElement>,
        location: Option<AnyElement>,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let _ = thread;
        let body = logic::visible_body(comment["body"].as_str().unwrap_or_default());
        let outcome = logic::outcome(&comment["reviewState"]);
        let state_label = comment["reviewState"]
            .as_str()
            .filter(|_| outcome.is_none())
            .map(|state| {
                let words = state.to_lowercase().replace('_', " ");
                let mut chars = words.chars();
                chars
                    .next()
                    .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                    .unwrap_or_default()
            });
        let id = comment["id"].as_str().unwrap_or_default().to_owned();
        div()
            .rounded(radius())
            .border_1()
            .border_color(theme.border.opacity(0.6))
            .bg(theme.background)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .rounded_t(radius())
                    .bg(theme.muted.opacity(0.25))
                    .px_3()
                    .py(dp(10.))
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(self.comment_identity(comment, theme, now))
                            .children(outcome.map(|outcome| outcome_badge(outcome, theme)))
                            .children(state_label.map(|label| {
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(label)
                            })),
                    )
                    .children(resolve)
                    .children(self.reaction_bar(comment, detail, theme, cx)),
            )
            .when(!reply, |card| card.children(location))
            .children(body.map(|body| {
                div().px_3().py_3().child(markdown(
                    ElementId::Name(format!("pr-comment-body-{id}").into()),
                    &body,
                    theme,
                ))
            }))
            .into_any_element()
    }

    /// The Guide tab with review guides on (`PullRequestGuideTab`): only its states before a
    /// guide exists, since this server cannot write one yet.
    fn guide_body(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let guide = self.guide.as_ref();
        let written = guide.is_some_and(|g| !g["guide"].is_null());
        let failure = self.guide_error.clone().or_else(|| {
            let run = &guide?["run"];
            (run["_tag"] == "Failed").then(|| run["detail"].as_str().unwrap_or_default().to_owned())
        });
        let (title, hint) = if self.guide_running {
            (
                t("Writing a review guide"),
                t("An agent is reading the change. A large one takes a few minutes. You can leave; you will be told when it is ready.").to_owned(),
            )
        } else if let Some(failure) = &failure {
            (t("Could not write a review guide"), failure.clone())
        } else if written {
            (
                t("Review guide"),
                "This guide was written elsewhere; open it in the web app to take the tour."
                    .to_owned(),
            )
        } else {
            (
                t("No review guide yet"),
                t("A guide is a tour of the change: stops through the code in reading order, with the calls only a maintainer can make.").to_owned(),
            )
        };
        div()
            .id("pr-guide-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.guide_scroll)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .px_4()
            .py_10()
            .text_center()
            .child(
                div()
                    .text_sm()
                    .line_height(dp(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(title),
            )
            .child(
                div()
                    .max_w(dp(448.))
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(hint),
            )
            .when(!written, |body| {
                body.child(
                    crate::settings::widgets::outline_button(
                        "pr-guide-write",
                        Some("scroll-text"),
                        if self.guide_running {
                            t("Reading the change...")
                        } else if failure.is_some() {
                            t("Try again")
                        } else {
                            t("Write guide")
                        },
                        false,
                        theme,
                    )
                    .when(self.guide_running, |b| b.opacity(0.64))
                    .on_click(cx.listener(|this, _, _, cx| this.write_guide(cx))),
                )
            })
            .into_any_element()
    }

    /// `PullRequestComposer`: the round button, and its popover over the panel's corner.
    fn composer(
        &self,
        detail: &Value,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let can_comment = detail["viewerPermissions"]["comment"] == true;
        let verdicts: Vec<&'static str> = ["comment", "approve", "request-changes"]
            .into_iter()
            .filter(|v| {
                detail["capabilities"]["review"]["verdicts"]
                    .as_array()
                    .is_some_and(|list| list.iter().any(|x| x == v))
                    && detail["viewerPermissions"]["verdicts"]
                        .as_array()
                        .is_some_and(|list| list.iter().any(|x| x == v))
            })
            .collect();
        if !can_comment && verdicts.is_empty() {
            return div().into_any_element();
        }
        let surface = if theme.is_dark() {
            theme.composer
        } else {
            theme.background
        };
        let button = div()
            .id("pr-composer-toggle")
            .absolute()
            .right_4()
            .bottom(dp(12.))
            .flex()
            .items_center()
            .justify_center()
            .size(dp(32.))
            .rounded_full()
            .border_1()
            .border_color(theme.border.opacity(0.6))
            .bg(surface)
            .shadow_sm()
            .map(crate::ui::css_blur)
            .cursor_pointer()
            .hover({
                let border = theme.border;
                move |style| style.border_color(border)
            })
            .tip(t("Comment on pull request"))
            .on_click(cx.listener(|this, _, window, cx| {
                this.composer_open = !this.composer_open;
                if this.composer_open {
                    let field = if this.composer_mode == ComposerMode::Review {
                        &this.review
                    } else {
                        &this.comment
                    };
                    let handle = gpui_kit::Focusable::focus_handle(field.read(cx), cx);
                    window.focus(&handle, cx);
                }
                cx.notify();
            }))
            .child(icon("message-square", dp(16.), theme.muted_foreground));
        if !self.composer_open {
            return button.into_any_element();
        }
        let review = self.composer_mode == ComposerMode::Review;
        let field = if review { &self.review } else { &self.comment };
        let focused = gpui_kit::Focusable::focus_handle(field.read(cx), cx).is_focused(window);
        // The review's comments on lines are not written here, so only its words count.
        let hint = match self.verdict {
            _ if !review => t("Leave a comment"),
            "approve" => t("Summarize your review (optional)"),
            "request-changes" if detail["provider"] == "forgejo" => {
                t("Summarize your review (required to request changes)")
            }
            _ => t("Summarize your review or add line comments"),
        };
        let empty = field.read(cx).value().trim().is_empty();
        let voice = self.voice();
        let (sends, speaks) = (voice.sends(cx), voice.phase(cx).is_busy());
        let speech = voice.controls(self.sending, theme, cx);
        let hints = field.read(cx).value().is_empty() && !voice.covers(cx);
        let tabs = (can_comment && !verdicts.is_empty()).then(|| {
            let toggle = |id: &'static str, label: &'static str, mode: ComposerMode| {
                let active = self.composer_mode == mode;
                div()
                    .id(id)
                    .flex()
                    .items_center()
                    .h(dp(24.))
                    .px(dp(11.))
                    .rounded(dp(6.))
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .when(active, |t| {
                        t.bg(crate::diff::header::segmented_active(theme))
                            .text_color(theme.foreground)
                    })
                    .when(!active, |t| t.text_color(theme.muted_foreground))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.composer_mode = mode;
                        let field = if mode == ComposerMode::Review {
                            &this.review
                        } else {
                            &this.comment
                        };
                        let handle = gpui_kit::Focusable::focus_handle(field.read(cx), cx);
                        window.focus(&handle, cx);
                        cx.notify();
                    }))
                    .child(label)
            };
            div()
                .flex()
                .items_center()
                .gap(dp(2.))
                .p(dp(2.))
                .rounded(radius())
                .bg(crate::diff::header::segmented_track(theme))
                .child(toggle(
                    "pr-composer-comment",
                    crate::i18n::meaning(0x29fb_3b6d_f867_952f, "Comment"),
                    ComposerMode::Comment,
                ))
                .child(toggle(
                    "pr-composer-review",
                    crate::i18n::meaning(0xd502_8d0a_8289_8ae7, "Review"),
                    ComposerMode::Review,
                ))
        });
        let state = detail["state"].as_str().unwrap_or("open");
        let follow_up = (!review)
            .then(|| match state {
                "open" if self.can("close") => Some(true),
                "closed" if self.can("reopen") => Some(false),
                _ => None,
            })
            .flatten();
        let sending = self.sending;
        let footer = if review {
            let verdict_open = self.menu == Some(Menu::Verdict);
            let (glyph, label) = verdict_presentation(self.verdict);
            let submittable = if speaks {
                sends
            } else {
                self.verdict == "approve" || !empty
            };
            div()
                .mt_2()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap_2()
                .children(speech)
                .when(verdicts.len() > 1, |row| {
                    row.child(
                        div()
                            .relative()
                            .child(
                                xs_button(
                                    "pr-verdict",
                                    Some(glyph),
                                    Some(label.into()),
                                    Kind::Outline,
                                    theme,
                                )
                                .gap(dp(6.))
                                .child(
                                    icon("chevron-down", dp(14.), theme.muted_foreground)
                                        .opacity(0.7)
                                        .mx(dp(-2.)),
                                )
                                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                    this.over_trigger = *hovered;
                                    cx.notify();
                                }))
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.toggle_menu(Menu::Verdict, cx);
                                    },
                                )),
                            )
                            .children(verdict_open.then(|| {
                                let rows = verdicts.iter().map(|verdict| {
                                    let verdict = *verdict;
                                    let (glyph, label) = verdict_presentation(verdict);
                                    let hover = theme.accent;
                                    let row = div()
                                        .id(ElementId::Name(format!("pr-verdict-{verdict}").into()))
                                        .flex()
                                        .items_center()
                                        .gap(dp(6.))
                                        .min_h(dp(28.))
                                        .px_2()
                                        .rounded(dp(4.))
                                        .cursor_pointer()
                                        .hover(move |style| style.bg(hover))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.verdict = verdict;
                                            this.menu = None;
                                            cx.notify();
                                        }))
                                        .child(icon(glyph, dp(12.), theme.foreground))
                                        .child(label);
                                    menu::reachable(row, label, hover)
                                });
                                let rows: Vec<_> = rows.collect();
                                deferred(
                                    div().absolute().bottom(dp(28.)).right_0().child(
                                        self.menu_surface("pr-verdict-menu", cx, theme)
                                            .min_w(dp(160.))
                                            .children(rows),
                                    ),
                                )
                                .with_priority(2)
                            })),
                    )
                })
                .child(
                    xs_button(
                        "pr-submit-review",
                        None,
                        Some(
                            if sending {
                                t("Submitting...")
                            } else {
                                t("Submit review")
                            }
                            .into(),
                        ),
                        Kind::Primary,
                        theme,
                    )
                    .when(!submittable || sending, |b| b.opacity(0.64))
                    .when(submittable && !sending, |b| {
                        b.on_click(cx.listener(|this, _, window, cx| this.send(false, window, cx)))
                    }),
                )
        } else {
            let disabled = !sends || sending;
            div()
                .mt_2()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap_2()
                .children(speech)
                .children(follow_up.map(|close| {
                    let armed = self.armed == Some("close-with-comment");
                    let label = if close {
                        if armed {
                            t("Confirm close?")
                        } else {
                            t("Close with comment")
                        }
                    } else {
                        t("Reopen with comment")
                    };
                    xs_button(
                        "pr-comment-close",
                        Some(if close {
                            "git-pull-request-closed"
                        } else {
                            "git-pull-request-arrow"
                        }),
                        Some(label.into()),
                        if close {
                            Kind::DestructiveOutline
                        } else {
                            Kind::Outline
                        },
                        theme,
                    )
                    .when(disabled, |b| b.opacity(0.64))
                    .when(!disabled, |b| {
                        b.on_click(cx.listener(move |this, _, window, cx| {
                            if !close || this.armed == Some("close-with-comment") {
                                this.armed = None;
                                this.send(true, window, cx);
                            } else {
                                this.armed = Some("close-with-comment");
                                cx.notify();
                            }
                        }))
                    })
                }))
                .child(
                    xs_button(
                        "pr-comment-send",
                        Some("send"),
                        Some(
                            if sending {
                                t("Posting...")
                            } else {
                                crate::i18n::meaning(0xe014_8ba1_3fb4_142d, "Comment")
                            }
                            .into(),
                        ),
                        Kind::Outline,
                        theme,
                    )
                    .when(disabled, |b| b.opacity(0.64))
                    .when(!disabled, |b| {
                        b.on_click(cx.listener(|this, _, window, cx| this.send(false, window, cx)))
                    }),
                )
        };
        let popover = div()
            .absolute()
            .right_4()
            .bottom(dp(52.))
            .w(dp(384.))
            .child(
                popup(theme)
                    .id("pr-composer")
                    .p_4()
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            this.composer_open = false;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .mb_3()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .children(tabs)
                            .child(
                                div()
                                    .id("pr-composer-close")
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(dp(24.))
                                    .rounded(radius())
                                    .cursor_pointer()
                                    .hover({
                                        let hover = theme.accent;
                                        move |style| style.bg(hover)
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.composer_open = false;
                                        cx.notify();
                                    }))
                                    .child(icon("x", dp(14.), theme.muted_foreground)),
                            ),
                    )
                    .child({
                        let framed = div()
                            .rounded(radius())
                            .border_1()
                            .border_color(theme.input)
                            .bg(field_bg(theme))
                            .shadow(shadow_xs(theme))
                            .text_sm()
                            .line_height(dp(20.))
                            .relative()
                            .when(focused, |field| focus_ring(field, theme))
                            .when(hints, |parent| {
                                parent.child(crate::ui::textarea_hint(hint, 11., 5., theme))
                            })
                            // With the field's own 8 by 2px, the web's 11 by 5px.
                            .child(crate::ui::resizable("pr-comment-resize", (70., 254.), {
                                let field = field.clone();
                                move |height| {
                                    Textarea::new(&field)
                                        .appearance(false)
                                        .small()
                                        .px(dp(3.))
                                        .py(dp(3.))
                                        .when_some(height, Textarea::h)
                                        .into_any_element()
                                }
                            }));
                        let framed = voice.cover(framed, 11., theme, cx);
                        voice.answers_shortcut(framed, self.sending)
                    })
                    .child(footer),
            );
        div()
            .child(deferred(popover).with_priority(1))
            .child(button)
            .into_any_element()
    }
}

impl PrDetail {
    /// The header condenses once the reader scrolls the title away, and comes back at the top.
    /// The scroll keeps its place across the swap (`compensationRef`).
    fn update_condensed(&mut self) {
        let handle = match self.tab {
            Tab::Summary => &self.summary_scroll,
            Tab::Timeline => &self.timeline_scroll,
            _ => return,
        };
        let top = -f32::from(handle.offset().y);
        if self.condensed {
            if top < 4. {
                self.condensed = false;
            }
        } else if top > CONDENSE_AT {
            self.condensed = true;
            let delta = 108. - 28.;
            handle.set_offset(gpui_kit::point(px(0.), px(-(top - delta).max(0.))));
        }
    }
}

fn verdict_presentation(verdict: &str) -> (&'static str, &'static str) {
    match verdict {
        "approve" => (
            "check",
            crate::i18n::meaning(0x1549_a5d9_6bbb_3b25, "Approve"),
        ),
        "request-changes" => ("circle-x", t("Request changes")),
        _ => (
            "message-square",
            crate::i18n::meaning(0x0bfe_ccb3_889f_efd7, "Comment"),
        ),
    }
}

impl Render for PrDetail {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let now = crate::time::now();
        self.update_condensed();
        self.follow_dictation(cx);
        let detail = self.detail.clone();
        let header = div()
            .flex()
            .flex_col()
            .flex_none()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(self.crumbs(&theme, cx))
            .when_some(detail.as_ref(), |header, detail| {
                header
                    .child(self.header_body(detail, &theme, now, cx))
                    .child(self.tab_bar(detail, &theme, cx))
            });
        let body: AnyElement = match (&detail, &self.detail_error) {
            (None, Some(error)) => div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .size_full()
                .px_4()
                .text_center()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(t("Pull requests unavailable")),
                )
                .child(
                    div()
                        .max_w(dp(448.))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(error.clone()),
                )
                .child(
                    crate::settings::widgets::outline_button(
                        "pr-retry",
                        Some("refresh-cw"),
                        t("Try again"),
                        true,
                        &theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.load(true, cx))),
                )
                .into_any_element(),
            (None, None) => div()
                .p_4()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(t("Loading…"))
                .into_any_element(),
            (Some(detail), _) => match self.tab {
                Tab::Summary => div()
                    .id("pr-summary-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.summary_scroll)
                    .child(self.summary(detail, &theme, now, cx))
                    .into_any_element(),
                Tab::Timeline => self.timeline_body(detail, &theme, now, cx),
                Tab::Guide => self.guide_body(&theme, cx),
                Tab::Code => match &self.code {
                    Some(code) => div().size_full().child(code.clone()).into_any_element(),
                    None => div().into_any_element(),
                },
            },
        };
        let composer = detail
            .as_ref()
            .map(|detail| self.composer(detail, &theme, window, cx));
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .font_family(ui_font())
            .when(!self.embedded, |panel| {
                panel.child(self.tab_strip(&theme, cx))
            })
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .children(composer),
            )
            .children(self.picker.clone().map(|input| {
                crate::issues::link_picker(
                    &self.session,
                    self.machine(cx).key,
                    &input,
                    window,
                    cx,
                    |thread| self.link_in(thread).is_some(),
                    PrDetail::link_thread,
                    |this, _| this.picker = None,
                )
            }))
    }
}
