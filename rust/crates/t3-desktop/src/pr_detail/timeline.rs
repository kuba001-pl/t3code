//! The Timeline tab (`PullRequestTimelineTab.tsx`): the pull request's life newest first, with
//! loose comments grouped, review threads as their own disclosures, verdicts, commits and the
//! opened/merged/closed markers on a connector line.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, ElementId, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div, px,
};
use serde_json::Value;

use super::PrDetail;
use super::logic::{self, Event, Outcome, Row};
use super::render::{Kind, emerald, meta_line, outcome_glyph, xs_button};
use crate::i18n::t;
use crate::issues::{avatar, markdown};
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

/// Where the row's marker sits: centred on the row, or its centre this far from the top.
#[derive(Clone, Copy)]
enum At {
    Middle,
    Center(f32),
}

fn login(actor: &Value) -> String {
    actor["login"].as_str().unwrap_or("ghost").to_owned()
}

/// `TimelineMarker`: a 32px tile on the background, over the connector line.
fn marker(content: AnyElement, at: At, theme: &Theme) -> gpui_kit::Div {
    let tile = div()
        .flex()
        .items_center()
        .justify_center()
        .size(dp(32.))
        .bg(theme.background)
        .child(content);
    match at {
        At::Middle => div()
            .absolute()
            .left_0()
            .top_0()
            .bottom_0()
            .flex()
            .items_center()
            .child(tile),
        At::Center(center) => div().absolute().left_0().top(px(center - 16.)).child(tile),
    }
}

/// `ActorTimelineMarker`: the actor's 28px avatar, or the fallback icon.
fn actor_marker(
    actor: Option<&Value>,
    fallback: &'static str,
    muted: bool,
    at: At,
    theme: &Theme,
) -> gpui_kit::Div {
    let content = match actor.filter(|a| a.is_object()) {
        Some(actor) => avatar(&login(actor), 28., theme)
            .text_size(dp(10.))
            .when(muted, |a| a.opacity(0.45))
            .into_any_element(),
        None => icon(fallback, dp(14.), theme.muted_foreground).into_any_element(),
    };
    marker(content, at, theme)
}

fn open_on_host(id: String, url: Option<String>, theme: &Theme) -> Option<AnyElement> {
    let url = url?;
    let hover = theme.accent;
    Some(
        div()
            .id(ElementId::Name(id.into()))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(24.))
            .mr(dp(-4.))
            .rounded(dp(8.))
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .tip(t("Open activity on host"))
            .on_click(move |_, _, cx| cx.open_url(&url))
            .child(icon("external-link", dp(12.), theme.muted_foreground))
            .into_any_element(),
    )
}

fn row() -> gpui_kit::Div {
    div().relative().mb_5().pl_12()
}

impl PrDetail {
    /// The tab bar's right side on the Timeline: counts, then the order toggle.
    pub(super) fn timeline_meta(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let pending = self.activity.is_none();
        let failed = self.activity_error.is_some();
        let count = |n: usize| {
            if failed {
                "-".to_owned()
            } else if pending {
                "…".to_owned()
            } else {
                n.to_string()
            }
        };
        let comments = self
            .activity
            .as_ref()
            .and_then(|a| a["commentCount"].as_u64())
            .unwrap_or(0) as usize;
        let approvals = logic::latest_outcomes(self.activity_comments(), self.activity_commits())
            .into_iter()
            .filter(|(_, outcome, stale)| *outcome == Outcome::Approved && !stale)
            .count();
        let stat = |glyph: &'static str, text: String| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(icon(glyph, dp(12.), theme.muted_foreground))
                .child(text)
                .into_any_element()
        };
        let mut segments = vec![
            stat("message-square", count(comments)),
            stat(
                "git-commit-horizontal",
                count(self.activity_commits().len()),
            ),
        ];
        if approvals > 0 {
            let tone = emerald(theme);
            segments.push(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_color(tone)
                    .child(icon("circle-check", dp(12.), tone))
                    .child(approvals.to_string())
                    .into_any_element(),
            );
        }
        div()
            .ml_auto()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                meta_line(segments, theme)
                    .whitespace_nowrap()
                    .text_size(dp(11.))
                    .line_height(dp(16.))
                    .when(pending || failed, |line| line.opacity(0.35)),
            )
            .child(
                xs_button(
                    "pr-timeline-order",
                    Some("arrow-down-up"),
                    Some(
                        if self.timeline_newest {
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
                    this.timeline_newest = !this.timeline_newest;
                    cx.notify();
                })),
            )
            .into_any_element()
    }

    pub(super) fn timeline_body(
        &self,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(activity) = &self.activity else {
            return div()
                .p_4()
                .text_xs()
                .text_color(
                    self.activity_error
                        .as_ref()
                        .map_or(theme.muted_foreground, |_| theme.error_foreground),
                )
                .child(
                    self.activity_error
                        .clone()
                        .unwrap_or_else(|| "Loading activity…".into()),
                )
                .into_any_element();
        };
        let rows = logic::timeline(detail, activity, self.timeline_newest);
        let newest_commit = self
            .activity_commits()
            .iter()
            .filter_map(|c| c["committedDate"].as_str())
            .filter_map(crate::time::parse_iso_ms)
            .max();
        let elements: Vec<AnyElement> = rows
            .iter()
            .map(|row| match row {
                Row::Comments(group) => self.timeline_group(group, theme, now, cx),
                Row::Event(Event::Thread(item)) => {
                    self.timeline_thread(item, detail, theme, now, cx)
                }
                Row::Event(Event::Commit(commit)) => commit_row(commit, theme, now),
                Row::Event(Event::Comment(comment)) => {
                    let outcome =
                        logic::outcome(&comment["reviewState"]).unwrap_or(Outcome::Dismissed);
                    let stale = newest_commit.is_some_and(|newest| {
                        crate::time::parse_iso_ms(comment["createdAt"].as_str().unwrap_or_default())
                            .is_some_and(|at| at < newest)
                    });
                    self.verdict_row(comment, outcome, stale, detail, theme, now, cx)
                }
                Row::Event(Event::Opened { at, actor }) => lifecycle(
                    Some(actor),
                    "git-pull-request-arrow",
                    t("Pull request opened"),
                    at,
                    theme,
                    now,
                ),
                Row::Event(Event::Merged { at }) => {
                    lifecycle(None, "git-merge", t("Pull request merged"), at, theme, now)
                }
                Row::Event(Event::Closed { at }) => lifecycle(
                    None,
                    "git-pull-request-closed",
                    t("Pull request closed"),
                    at,
                    theme,
                    now,
                ),
            })
            .collect();
        div()
            .id("pr-timeline-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.timeline_scroll)
            .px_4()
            .child(
                div()
                    .relative()
                    .mx_auto()
                    .w_full()
                    .max_w(dp(768.))
                    .pt_5()
                    .pb(dp(84.))
                    .child(
                        div()
                            .absolute()
                            .left(dp(15.))
                            .top(dp(24. + 20.))
                            .bottom(dp(40. + 64.))
                            .w(px(1.))
                            .bg(theme.border.opacity(0.45)),
                    )
                    .children(elements),
            )
            .into_any_element()
    }

    fn timeline_reactions(
        &self,
        comment: &Value,
        detail: &Value,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let has = comment["reactions"]
            .as_array()
            .is_some_and(|r| !r.is_empty());
        let can = detail["capabilities"]["reactions"] == true;
        (has || can)
            .then(|| self.reaction_bar(comment, detail, theme, cx))
            .flatten()
    }

    #[allow(clippy::too_many_arguments)]
    fn verdict_row(
        &self,
        comment: &Value,
        outcome: Outcome,
        stale: bool,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (glyph, tone) = outcome_glyph(outcome, theme);
        let body = logic::visible_body(comment["body"].as_str().unwrap_or_default());
        let id = comment["id"].as_str().unwrap_or_default().to_owned();
        let mut meta = vec![
            div()
                .child(crate::time::relative_ago(
                    comment["createdAt"].as_str().unwrap_or_default(),
                    now,
                ))
                .into_any_element(),
        ];
        if let Some(path) = comment["path"].as_str() {
            meta.push(path_segment(path, theme));
        }
        row()
            .child(actor_marker(
                Some(&comment["author"]),
                glyph,
                false,
                At::Center(24.),
                theme,
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .py(dp(6.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(dp(6.))
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .child(actor_name(&comment["author"], theme))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if stale {
                                                theme.muted_foreground.opacity(0.7)
                                            } else {
                                                tone
                                            })
                                            .child(outcome.label().to_lowercase()),
                                    ),
                            )
                            .child(
                                meta_line(meta, theme)
                                    .mt(dp(2.))
                                    .text_size(dp(11.))
                                    .line_height(dp(16.))
                                    .text_color(theme.muted_foreground),
                            ),
                    )
                    .children(self.timeline_reactions(comment, detail, theme, cx))
                    .children(open_on_host(
                        format!("pr-tl-open-{id}"),
                        comment["url"].as_str().map(str::to_owned),
                        theme,
                    )),
            )
            .children(body.map(|body| {
                div().mt_3().child(markdown(
                    ElementId::Name(format!("pr-tl-body-{id}").into()),
                    &body,
                    theme,
                ))
            }))
            .into_any_element()
    }

    fn timeline_group(
        &self,
        group: &[Value],
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let oldest = if self.timeline_newest {
            group.last()
        } else {
            group.first()
        };
        let key = format!(
            "timeline:comments:{}",
            oldest.and_then(|c| c["id"].as_str()).unwrap_or_default()
        );
        let open = self.expanded.contains(&key);
        let mut actors: Vec<&Value> = Vec::new();
        for comment in group {
            let author = &comment["author"];
            if author.is_object() && !actors.iter().any(|a| a["login"] == author["login"]) {
                actors.push(author);
            }
        }
        let first_at = group
            .first()
            .and_then(|c| c["createdAt"].as_str())
            .unwrap_or_default();
        let plural =
            |n: usize, one: &str, other: &str| format!("{n} {}", if n == 1 { one } else { other });
        let toggle = key.clone();
        row()
            .child(actor_marker(
                actors.first().copied(),
                "message-square",
                !open,
                At::Center(24.),
                theme,
            ))
            .child(
                div()
                    .id(ElementId::Name(format!("pr-tl-group-{key}").into()))
                    .flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_3()
                    .py_2()
                    .cursor_pointer()
                    .when(!open, |trigger| trigger.opacity(0.55))
                    .hover(|style| style.opacity(1.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.expanded.remove(&toggle) {
                            this.expanded.insert(toggle.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if open {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(plural(group.len(), "comment", "comments")),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(dp(10.))
                                    .line_height(dp(14.))
                                    .text_color(theme.muted_foreground)
                                    .child(format!(
                                        "{} · {}",
                                        plural(actors.len(), "author", "authors"),
                                        crate::time::relative_ago(first_at, now)
                                    )),
                            ),
                    )
                    .child(icon(
                        if open { "chevron-up" } else { "chevron-down" },
                        dp(14.),
                        theme.muted_foreground,
                    )),
            )
            .when(open, |row| {
                row.child(
                    div()
                        .mt_1()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(group.iter().map(|comment| {
                            self.conversation_card(comment, true, None, false, theme, now, cx)
                        })),
                )
            })
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn conversation_card(
        &self,
        comment: &Value,
        show_path: bool,
        resolve: Option<AnyElement>,
        reply: bool,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detail = self.detail.clone().unwrap_or(Value::Null);
        let id = comment["id"].as_str().unwrap_or_default().to_owned();
        let body = logic::visible_body(comment["body"].as_str().unwrap_or_default());
        let verb = if comment["kind"] == "review" {
            "reviewed"
        } else {
            "commented"
        };
        let mut meta = vec![
            div()
                .child(crate::time::relative_ago(
                    comment["createdAt"].as_str().unwrap_or_default(),
                    now,
                ))
                .into_any_element(),
        ];
        if show_path && let Some(path) = comment["path"].as_str() {
            meta.push(path_segment(path, theme));
        }
        let state = comment["reviewState"].as_str().map(|state| {
            let words = state.to_lowercase().replace(['_', '-'], " ");
            let mut chars = words.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
                .unwrap_or_default()
        });
        let _ = reply;
        div()
            .py_2()
            .child(
                div().px_2().child(
                    div()
                        .flex()
                        .flex_wrap()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap(dp(6.))
                                        .text_xs()
                                        .line_height(dp(16.))
                                        .child(actor_name(&comment["author"], theme))
                                        .child(div().text_color(theme.muted_foreground).child(verb))
                                        .children(state.map(|state| {
                                            div()
                                                .text_size(dp(10.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.muted_foreground)
                                                .child(state)
                                        })),
                                )
                                .child(
                                    meta_line(meta, theme)
                                        .mt_1()
                                        .text_size(dp(11.))
                                        .line_height(dp(16.))
                                        .text_color(theme.muted_foreground),
                                ),
                        )
                        .children(resolve)
                        .children(self.timeline_reactions(comment, &detail, theme, cx))
                        .children(open_on_host(
                            format!("pr-tl-open-{id}"),
                            comment["url"].as_str().map(str::to_owned),
                            theme,
                        )),
                ),
            )
            .children(body.map(|body| {
                div().px_2().pb_2().child(div().mt_3().child(markdown(
                    ElementId::Name(format!("pr-tl-body-{id}").into()),
                    &body,
                    theme,
                )))
            }))
            .into_any_element()
    }

    fn timeline_thread(
        &self,
        item: &logic::Item,
        detail: &Value,
        theme: &Theme,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(thread) = item.thread.as_ref() else {
            return div().into_any_element();
        };
        let resolved = thread["isResolved"] == true;
        let dismissed = logic::outcome(&item.root["reviewState"]) == Some(Outcome::Dismissed);
        let key = format!("timeline:thread:{}", item.id);
        let expanded = (!resolved && !dismissed) ^ self.expanded.contains(&key);
        let replies = item.replies.len()
            + thread["commentCount"].as_u64().map_or(0, |count| {
                (count as usize).saturating_sub(item.replies.len() + 1)
            });
        let location = match thread["path"].as_str() {
            None => div()
                .min_w_0()
                .truncate()
                .child(t("Overview"))
                .into_any_element(),
            Some(path) => div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(icon("file-code-2", dp(12.), theme.muted_foreground))
                .child(div().min_w_0().truncate().font_family(mono_font()).child(
                    match thread["line"].as_u64() {
                        Some(line) => format!("{path}:{line}"),
                        None => path.to_owned(),
                    },
                ))
                .into_any_element(),
        };
        let success = theme.success_foreground;
        let toggle = key.clone();
        let hover = theme.foreground;
        let resolve = {
            let can_resolve = detail["capabilities"]["review"]["resolve"] == true
                && detail["viewerPermissions"]["resolve"] != false
                && thread["canResolve"] != false;
            can_resolve.then(|| {
                let id = thread["id"].as_str().unwrap_or_default().to_owned();
                xs_button(
                    ElementId::Name(format!("pr-tl-resolve-{id}").into()),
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
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_resolution(id.clone(), !resolved, cx);
                }))
                .into_any_element()
            })
        };
        row()
            .child(actor_marker(
                Some(&item.root["author"]),
                "message-square",
                !expanded,
                At::Center(16.),
                theme,
            ))
            .child(
                div()
                    .id(ElementId::Name(format!("pr-tl-thread-{}", item.id).into()))
                    .flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_2()
                    .cursor_pointer()
                    .text_size(dp(11.))
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .hover(move |style| style.text_color(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.expanded.remove(&toggle) {
                            this.expanded.insert(toggle.clone());
                        }
                        cx.notify();
                    }))
                    .child(location)
                    .when(resolved, |row| {
                        row.child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_1()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(success)
                                .child(icon("circle-check", dp(12.), success))
                                .child(crate::i18n::meaning(0x3781_9cf9_b549_b56b, "Resolved")),
                        )
                    })
                    .when(dismissed, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .font_weight(FontWeight::MEDIUM)
                                .child(t("Review dismissed")),
                        )
                    })
                    .when(thread["isOutdated"] == true, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .font_weight(FontWeight::MEDIUM)
                                .child(t("Outdated")),
                        )
                    })
                    .when(!expanded, |row| {
                        let mut text = format!("· {}", login(&item.root["author"]));
                        if replies > 0 {
                            text.push_str(" · ");
                            text.push_str(&crate::i18n::counted(
                                replies,
                                "{n} reply",
                                "{n} replies",
                            ));
                        }
                        row.child(div().flex_none().child(text))
                    })
                    .child(div().ml_auto().child(icon(
                        if expanded {
                            "chevron-up"
                        } else {
                            "chevron-down"
                        },
                        dp(14.),
                        theme.muted_foreground,
                    ))),
            )
            .when(expanded, |row| {
                row.child(self.conversation_card(&item.root, false, resolve, false, theme, now, cx))
                    .when(!item.replies.is_empty(), |row| {
                        row.child(
                            div()
                                .ml_2()
                                .pl_3()
                                .border_l_1()
                                .border_color(theme.border.opacity(0.6))
                                .flex()
                                .flex_col()
                                .gap_1()
                                .children(item.replies.iter().map(|reply| {
                                    self.conversation_card(reply, false, None, true, theme, now, cx)
                                })),
                        )
                    })
            })
            .into_any_element()
    }
}

fn actor_name(actor: &Value, theme: &Theme) -> impl IntoElement {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(login(actor))
}

fn path_segment(path: &str, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_1()
        .child(icon("file-code-2", dp(12.), theme.muted_foreground))
        .child(div().truncate().child(path.to_owned()))
        .into_any_element()
}

fn commit_row(commit: &Value, theme: &Theme, now: i64) -> AnyElement {
    let oid = commit["oid"].as_str().unwrap_or_default();
    let author = commit["authors"].as_array().and_then(|a| a.first());
    let headline = commit["messageHeadline"]
        .as_str()
        .filter(|h| !h.is_empty())
        .unwrap_or(t("Untitled commit"))
        .to_owned();
    row()
        .child(actor_marker(
            author,
            "git-commit-horizontal",
            false,
            At::Middle,
            theme,
        ))
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(dp(10.))
                .py(dp(6.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_xs()
                                .line_height(dp(16.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(headline),
                        )
                        .child(
                            div()
                                .mt_1()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .text_size(dp(10.))
                                .line_height(dp(14.))
                                .text_color(theme.muted_foreground)
                                .child(
                                    div()
                                        .font_family(mono_font())
                                        .child(oid.chars().take(7).collect::<String>()),
                                )
                                .child(crate::time::relative_ago(
                                    commit["committedDate"].as_str().unwrap_or_default(),
                                    now,
                                )),
                        ),
                )
                .when_some(
                    commit["additions"]
                        .as_u64()
                        .zip(commit["deletions"].as_u64()),
                    |row, (add, del)| {
                        row.child(
                            div()
                                .ml_auto()
                                .flex()
                                .flex_none()
                                .gap_1()
                                .font_family(mono_font())
                                .text_size(dp(10.))
                                .child(
                                    div()
                                        .text_color(crate::diff::view::addition_foreground(theme))
                                        .child(format!("+{add}")),
                                )
                                .child(
                                    div()
                                        .text_color(crate::diff::view::deletion_foreground(theme))
                                        .child(format!("-{del}")),
                                ),
                        )
                    },
                ),
        )
        .into_any_element()
}

fn lifecycle(
    actor: Option<&Value>,
    glyph: &'static str,
    label: &'static str,
    at: &str,
    theme: &Theme,
    now: i64,
) -> AnyElement {
    row()
        .child(marker(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(dp(28.))
                .bg(theme.background)
                .child(icon(glyph, dp(14.), theme.muted_foreground))
                .into_any_element(),
            At::Middle,
            theme,
        ))
        .child(
            div()
                .py(dp(6.))
                .text_xs()
                .line_height(dp(16.))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(dp(6.))
                        .children(
                            actor
                                .filter(|a| a.is_object())
                                .map(|a| actor_name(a, theme)),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.foreground)
                                .child(label),
                        ),
                )
                .child(
                    div()
                        .mt(dp(2.))
                        .text_size(dp(11.))
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(crate::time::relative_ago(at, now)),
                ),
        )
        .into_any_element()
}
