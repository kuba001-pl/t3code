//! The Limits view (`UsageLimitsPooled.tsx`): what is left of every agent's subscriptions, a bar
//! to each window with a segment to each account.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, Bounds, Context, Div, FocusHandle, FontWeight, Hsla,
    InteractiveElement, IntoElement, ParentElement, PathBuilder, Pixels, Stateful,
    StatefulInteractiveElement, Styled, Task, Window, anchored, canvas, deferred, div, point, px,
};
use serde_json::json;
use t3_client::t3_protocol::shell::ServerKey;

use super::limits::{
    self, Account, Agent, Credit, Link, Member, Pace, Place, Pool, Refill, Window as Limit,
};
use super::{PROVIDERS, UsageView, driver_of, heading, provider_color, tabular};
use crate::dialog::{self, Confirm, ConfirmFocus};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::pages::providers::{accent_foreground, driver_label, initials, parse_hex};
use crate::settings::pages::source_control::redact;
use crate::settings::store::client_value;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::theme_palette::oklch;
use crate::time;
use crate::ui::{Tipped as _, driver_icon, icon};

const HOVER_DELAY: Duration = Duration::from_millis(300);
/// Enough to cross from a control to its popover.
const LEAVE_DELAY: Duration = Duration::from_millis(120);
const REFRESH_EVERY: i64 = 5 * 60_000;
/// `@2xl/pool`: from here on a bar's segments have room for names.
const ROOMY: f32 = 672.;
const GAP: f32 = 4.;

/// When each machine may next be asked for its limits on its own (`limitsRefreshAfter`).
#[derive(Default)]
struct Cooldowns(HashMap<ServerKey, i64>);

impl gpui_kit::Global for Cooldowns {}

/// What a popover belongs to.
#[derive(Clone, PartialEq)]
enum Spot {
    /// A pool and an account's column in it.
    Segment(String, String),
    Link(String),
}

struct Popover {
    spot: Spot,
    /// Its control's place in the window.
    control: Rc<Cell<Bounds<Pixels>>>,
    /// Clicked open: it stays when the pointer leaves.
    pinned: bool,
    revealed: bool,
}

/// The use of a reset credit from a segment, and what came of it.
struct Redeem {
    busy: bool,
    status: Option<String>,
}

struct Asked {
    spot: (String, String),
    machine: ServerKey,
    credit: Credit,
}

pub struct Limits {
    /// Advances with a refresh only: a ticking page would repaint all the time.
    pub now: i64,
    /// The machines a press on Refresh waits for.
    refreshing: HashSet<ServerKey>,
    popover: Option<Popover>,
    /// The popover that opens, or the open one that closes, after a moment.
    hover: Option<Task<()>>,
    asked: Option<Asked>,
    redeems: HashMap<(String, String), Redeem>,
    pub stops: [FocusHandle; 1],
    confirm: ConfirmFocus,
}

impl Limits {
    pub fn new(cx: &mut App) -> Self {
        Self {
            now: time::now_ms(),
            refreshing: HashSet::new(),
            popover: None,
            hover: None,
            asked: None,
            redeems: HashMap::new(),
            stops: [cx.focus_handle()],
            confirm: ConfirmFocus::new(cx),
        }
    }

    pub fn refreshing(&self) -> bool {
        !self.refreshing.is_empty()
    }

    pub fn close_popover(&mut self) -> bool {
        self.hover = None;
        self.popover.take().is_some()
    }

    pub fn has_popover(&self) -> bool {
        self.popover.is_some()
    }
}

/// How a segment is drawn, whatever it holds.
struct Look {
    width: f32,
    roomy: bool,
    named: bool,
    show_used: bool,
    now: i64,
}

/// `usageLimitDisplayPercent`.
fn displayed(left: f64, show_used: bool) -> f64 {
    if show_used { 100. - left } else { left }
}

fn account_initials(email: &str) -> String {
    let (local, domain) = email.split_once('@').unwrap_or((email, ""));
    let letters: String = [local, domain]
        .iter()
        .filter_map(|part| part.chars().next())
        .collect();
    if letters.is_empty() {
        "?".into()
    } else {
        letters.to_uppercase()
    }
}

/// `AccountChip`.
fn chip(email: &str) -> Div {
    let hash = email.encode_utf16().fold(0_i32, |hash, unit| {
        hash.wrapping_mul(31).wrapping_add(i32::from(unit))
    });
    let hue = f64::from(hash.unsigned_abs() % 360);
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size_4()
        .rounded_full()
        .text_size(dp(10.))
        .line_height(dp(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .bg(oklch(0.85, 0.08, hue))
        .text_color(oklch(0.35, 0.1, hue))
        .child(account_initials(email))
}

/// `AccountName`.
fn name(account: &Account, theme: &Theme) -> Div {
    let name = div()
        .min_w_0()
        .truncate()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground);
    match (&account.name, &account.email) {
        (Some(text), _) => name.child(text.clone()),
        (None, Some(email)) => name.flex_none().child(chip(email)),
        (None, None) => name.child(driver_label(&account.driver)),
    }
}

/// `AccountAvatar`.
fn avatar(account: &Account, theme: &Theme) -> Option<AnyElement> {
    if account.redeem.is_none() {
        return Some(chip(account.email.as_ref()?).into_any_element());
    }
    let badge = account.name.as_ref().map(|name| {
        let accent = account.accent.as_deref().and_then(parse_hex);
        let (fill, ink) = match accent {
            Some(accent) => (accent, accent_foreground(accent)),
            None => (theme.card, theme.muted_foreground),
        };
        div()
            .absolute()
            .right_0()
            .bottom_0()
            .flex()
            .items_center()
            .justify_center()
            .h(dp(14.))
            .min_w(dp(14.))
            .px(dp(2.))
            .rounded_full()
            .border_1()
            .border_color(theme.popover)
            .bg(fill)
            .text_size(dp(8.))
            .line_height(dp(8.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(ink)
            .child(initials(name))
    });
    Some(
        div()
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size_5()
            .child(driver_icon(&account.driver, dp(16.), theme))
            .children(badge)
            .into_any_element(),
    )
}

/// The stripes over what a reset gives back: 45° lines in 7px tiles, cut at the bar's corners.
fn hatch(color: Hsla) -> impl IntoElement {
    const TILE: f32 = 7.;
    const CORNER: f32 = 6.;
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            let inside = |x: f32, y: f32| {
                let (dx, dy) = (
                    (CORNER - x).max(x - width + CORNER),
                    (CORNER - y).max(y - height + CORNER),
                );
                (0. ..=width).contains(&x) && (dx <= 0. || dy <= 0. || dx.hypot(dy) <= CORNER)
            };
            let mut path = PathBuilder::stroke(px(1.));
            let mut sum = 2.12;
            while sum < width + height {
                let on = (0..=height as usize * 2)
                    .map(|half| half as f32 / 2.)
                    .filter(|y| inside(sum - y, *y));
                let ends = on.fold(None, |ends: Option<(f32, f32)>, y| {
                    Some((ends.map_or(y, |(top, _)| top), y))
                });
                if let Some((top, bottom)) = ends {
                    let at = |y: f32| bounds.origin + point(px(sum - y), px(y));
                    path.move_to(at(top));
                    path.line_to(at(bottom));
                }
                sum += TILE;
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, color.opacity(0.2));
            }
        },
    )
    .size_full()
}

/// A segment's bar: its track, what is left, the stripes of its refill, and the mark of an even
/// pace in a gap of its own.
fn bar(limit: &Limit, refill: f64, color: Hsla, look: &Look, theme: &Theme) -> Div {
    let left = limit.left();
    let share = |percent: f64| look.width * percent as f32 / 100.;
    let fill = share(displayed(left, look.show_used));
    let stripes = share((100. - left).min(refill));
    let layers = || {
        div()
            .absolute()
            .top_0()
            .w(px(look.width))
            .h_full()
            .rounded(dp(6.))
            .bg(theme.muted)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(fill))
                    .h_full()
                    .rounded(dp(6.))
                    .bg(color.opacity(0.35)),
            )
            .when(stripes > 0., |bar| {
                let end = if look.show_used { fill } else { look.width };
                bar.child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(end - stripes))
                        .w(px(stripes))
                        .h_full()
                        .child(hatch(color)),
                )
            })
    };
    let bar = div().absolute().inset_0();
    let pace = limit.time_left(look.now).filter(|_| look.width >= 6.);
    let Some(pace) = pace else {
        return bar.child(layers());
    };
    let at = share(displayed(pace, look.show_used)).clamp(3., look.width - 3.);
    let half = |from: f32, to: f32| {
        div()
            .absolute()
            .top_0()
            .left(px(from))
            .w(px((to - from).max(0.)))
            .h_full()
            .overflow_hidden()
            .child(layers().left(px(-from)))
    };
    bar.child(half(0., at - 3.))
        .child(half(at + 3., look.width))
        .child(
            div()
                .absolute()
                .top(dp(2.))
                .bottom(dp(2.))
                .left(px(at - 1.))
                .w(dp(2.))
                .rounded_full()
                .bg(theme.foreground),
        )
}

/// A ticket and how many reset credits are banked.
fn tickets(count: u64, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(dp(2.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(icon("ticket", dp(12.), theme.foreground))
        .child(count.to_string())
}

/// "↻ 2h 5m · 3" of a segment or its legend.
fn resets(account: &Account, limit: &Limit, now: i64, theme: &Theme) -> Option<Div> {
    let time = limit.resets_in(now, true);
    let credits = account.credits();
    if time.is_none() && credits == 0 {
        return None;
    }
    let dot = (time.is_some() && credits > 0)
        .then(|| div().text_color(theme.muted_foreground).child("·"));
    Some(
        tabular(div())
            .flex()
            .items_center()
            .gap(dp(6.))
            .text_size(dp(11.))
            .line_height(dp(16.))
            .whitespace_nowrap()
            .children(time)
            .children(dot)
            .children((credits > 0).then(|| tickets(credits, theme))),
    )
}

pub(super) fn pace_icon(pace: Pace, id: String, theme: &Theme) -> impl IntoElement + use<> {
    let (glyph, label) = match pace {
        Pace::Ahead => (
            "trending-up",
            t("Ahead of pace: spending faster than the window elapses"),
        ),
        Pace::On => ("gauge", t("On pace with the window")),
        Pace::Under => (
            "trending-down",
            t("Under pace: headroom left for the rest of the window"),
        ),
    };
    div()
        .id(gpui_kit::ElementId::Name(id.into()))
        .flex()
        .child(icon(glyph, dp(14.), theme.muted_foreground))
        .tip(label)
}

fn note(text: impl Into<gpui_kit::SharedString>, theme: &Theme) -> Div {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(text.into())
}

/// A line of the popover: a label and what it says.
fn detail(label: &'static str, text: String, theme: &Theme) -> Div {
    div()
        .flex()
        .gap_3()
        .child(
            div()
                .flex_none()
                .w(dp(72.))
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(tabular(div()).flex_1().min_w_0().child(text))
}

fn manage(link: &Link, theme: &Theme) -> Stateful<Div> {
    let url = link.url.clone();
    let ring = dialog::focus_ring(theme);
    let id = gpui_kit::ElementId::Name(format!("usage-manage-{url}").into());
    widgets::ghost_muted_button(id, None, Some(t("Manage usage").into()), 24., theme)
        .tab_index(0)
        .focus_visible(move |style| style.shadow(vec![ring]))
        .child(icon("external-link", dp(14.), theme.muted_foreground).mx(dp(widgets::ICON_INSET)))
        .on_click(move |_, _, cx| cx.open_url(&url))
}

impl UsageView {
    /// Has the counted machines read their agents' limits again. On the page's own account only
    /// every five minutes.
    pub(super) fn refresh_limits(&mut self, automatic: bool, cx: &mut Context<Self>) {
        let now = time::now_ms();
        let session = self.session.read(cx);
        let mut keys: Vec<ServerKey> = (session.machines.iter())
            .filter(|machine| {
                machine.is_connected()
                    && !machine.server_config.is_null()
                    && self.counts(machine.key)
            })
            .map(|machine| machine.key)
            .collect();
        let after = &mut cx.default_global::<Cooldowns>().0;
        if automatic {
            keys.retain(|key| after.get(key).is_none_or(|after| now >= *after));
        }
        for key in &keys {
            after.insert(*key, now + REFRESH_EVERY);
        }
        if !automatic {
            self.limits.refreshing = keys.iter().copied().collect();
        }
        for key in keys {
            let view = cx.entity().downgrade();
            self.session.update(cx, |session, cx| {
                session.rpc_on(
                    key,
                    "server.refreshProviders",
                    json!({ "limitsOnly": true, "fresh": !automatic }),
                    cx,
                    move |_, _, cx| {
                        let now = time::now_ms();
                        let after = &mut cx.default_global::<Cooldowns>().0;
                        after.insert(key, now + REFRESH_EVERY);
                        cx.defer(move |cx| {
                            let _ = view.update(cx, |view, cx| {
                                if !automatic {
                                    view.limits.refreshing.remove(&key);
                                }
                                view.limits.now = now;
                                cx.notify();
                            });
                        });
                    },
                );
            });
        }
        cx.notify();
    }

    /// What the counted machines and the shown providers have (`UsageLimitsSection`).
    fn limit_data(&self, cx: &Context<Self>) -> Data {
        let hidden: Vec<&str> = (PROVIDERS.into_iter())
            .filter(|kind| self.hidden.contains(*kind))
            .map(driver_of)
            .collect();
        let session = self.session.read(cx);
        let places: Vec<Place> = (session.listed_machines().into_iter())
            .filter(|machine| self.counts(machine.key))
            .map(|machine| {
                let sources = machine.server_config["usageLimitSources"].as_array();
                let sources = (sources.into_iter().flatten()).filter_map(|source| {
                    let mut source = source.clone();
                    let accounts = source["accounts"].as_array_mut();
                    if let Some(accounts) = accounts.filter(|accounts| !accounts.is_empty()) {
                        accounts.retain(|account| {
                            !hidden.contains(&account["driver"].as_str().unwrap_or_default())
                        });
                        if accounts.is_empty() {
                            return None;
                        }
                    }
                    Some(source)
                });
                Place {
                    key: machine.key,
                    label: machine.environment_label(),
                    providers: (machine.providers.iter())
                        .filter(|provider| !hidden.contains(&&*provider.driver))
                        .collect(),
                    sources: sources.collect(),
                }
            })
            .collect();
        Data {
            agents: limits::pools(limits::accounts(&places), self.limits.now),
            quotas: limits::quota_sources(&places),
            links: limits::links(&places),
            notices: limits::notices(&places),
        }
    }

    pub(super) fn limits_section(
        &mut self,
        width: f32,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let data = self.limit_data(cx);
        let show_used = client_value("usageLimitsShowUsed", cx) == true;
        let gone = (self.limits.popover.as_ref()).is_some_and(|open| !data.holds(&open.spot));
        if gone {
            self.limits.close_popover();
        }
        let wide = f32::from(window.viewport_size().width) >= 768.;
        let look = |columns: usize| {
            let bar = width - 34. - if wide { 200. } else { 0. };
            Look {
                width: (bar - GAP * (columns as f32 - 1.)) / columns as f32,
                roomy: bar >= ROOMY,
                named: columns > 1,
                show_used,
                now: self.limits.now,
            }
        };
        let empty = data.is_empty().then(|| {
            div()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(t(
                    "No provider on the selected environments reports subscription limits.",
                ))
        });
        let agents = data.agents.iter().map(|agent| {
            let links = (data.links.iter())
                .filter(|link| link.driver == agent.driver)
                .map(|link| self.link_info(link, theme, cx));
            let mark = div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size_5()
                .child(driver_icon(&agent.driver, dp(16.), theme));
            let head = div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(mark)
                        .child(heading(driver_label(&agent.driver))),
                )
                .children(links);
            let cards = (agent.pools.iter()).map(|pool| {
                self.pool_card(agent, pool, &look(pool.columns.len()), wide, (theme, cx))
            });
            let cards: Vec<Div> = cards.collect();
            div().flex().flex_col().gap_3().child(head).children(cards)
        });
        let agents: Vec<Div> = agents.collect();
        let quotas = (data.quotas.iter()).map(|(label, accounts)| {
            let accounts = accounts.iter().map(|account| {
                let windows = account["windows"].as_array().into_iter().flatten();
                let lines = windows.map(|window| {
                    let window = Limit::new(window);
                    let share = displayed(window.left(), show_used);
                    let text = if show_used {
                        tr!("{used}% used", used = share)
                    } else {
                        tr!("{remaining}% left", remaining = share)
                    };
                    let resets = (window.resets_text(self.limits.now))
                        .map_or_else(String::new, |resets| format!(" · {resets}"));
                    div()
                        .flex()
                        .justify_between()
                        .gap_3()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(window.label.clone())
                        .child(format!("{text}{resets}"))
                });
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(heading(
                        account["label"].as_str().unwrap_or_default().to_owned(),
                    ))
                    .children(lines)
            });
            card(theme)
                .flex()
                .flex_col()
                .gap_3()
                .child(heading(label.clone()))
                .children(accounts)
        });
        let unplaced = (data.links.iter())
            .filter(|link| !data.agents.iter().any(|agent| agent.driver == link.driver))
            .map(|link| {
                let mark = link
                    .is_chatgpt()
                    .then(|| driver_icon("codex", dp(20.), theme));
                card(theme)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_3()
                            .children(mark)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .gap_1()
                                    .child(heading(link.label.clone()))
                                    .child(note(link.accounts.join(", "), theme))
                                    .children(
                                        link.text().map(|text| note(text, theme).max_w(dp(576.))),
                                    ),
                            ),
                    )
                    .child(manage(link, theme))
            });
        let popover = self.popover(&data, show_used, theme, cx);
        div()
            .flex()
            .flex_col()
            .gap_8()
            .children(empty)
            .children(agents)
            .children(quotas)
            .children(unplaced)
            .children(notices(&data.notices, theme))
            .children(popover)
            .into_any_element()
    }

    /// `PoolWindowCard`.
    fn pool_card(
        &self,
        agent: &Agent,
        pool: &Pool,
        look: &Look,
        wide: bool,
        (theme, cx): (&Theme, &Context<Self>),
    ) -> Div {
        let now = self.limits.now;
        let next = (pool.refills.iter())
            .find(|refill| refill.at > now && refill.restores > 0.)
            .filter(|_| pool.columns.len() > 1)
            .map(|refill| {
                tabular(note("", theme))
                    .flex()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(format!("↻ +{}%", refill.restores)),
                    )
                    .child(format!(
                        "\u{a0}{}",
                        tr!(
                            "in {duration}",
                            duration = limits::duration(refill.at - now)
                        )
                    ))
            });
        let id = format!("{}/{}", agent.driver, pool.id);
        let label = (!pool.label.is_empty()).then(|| heading(pool.label.clone()));
        let figures = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap_1()
            .when(wide, |figures| figures.w(dp(176.)))
            .children(label)
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(
                        tabular(div())
                            .text_size(dp(30.))
                            .line_height(dp(36.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("{}%", displayed(pool.left, look.show_used))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            // Its line shares the number's baseline in a browser.
                            .relative()
                            .top(dp(-2.))
                            .text_sm()
                            .line_height(dp(20.))
                            .text_color(theme.muted_foreground)
                            .child(if look.show_used { t("used") } else { t("left") })
                            .children(
                                pool.pace
                                    .map(|pace| pace_icon(pace, format!("pace-{id}"), theme)),
                            ),
                    ),
            )
            .children(next);
        let about = limits::description(&agent.driver, pool).map(|text| note(text, theme));
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .rounded(crate::theme::radius())
            .border_1()
            .border_color(widgets::fade(theme.border, 0.6))
            .child(
                div()
                    .flex()
                    .map(|row| {
                        if wide {
                            row.items_center().gap_6()
                        } else {
                            row.flex_col().gap_3()
                        }
                    })
                    .child(figures)
                    .child(self.pool_bar(&id, agent, pool, look, (theme, cx))),
            )
            .children(about)
    }

    /// `PoolBar`: the segments in a row, a numbered legend under them where they are narrow, and
    /// how the use of a reset credit went.
    fn pool_bar(
        &self,
        id: &str,
        agent: &Agent,
        pool: &Pool,
        look: &Look,
        (theme, cx): (&Theme, &Context<Self>),
    ) -> Div {
        let kind = PROVIDERS
            .into_iter()
            .find(|kind| driver_of(kind) == agent.driver);
        let own = kind.map_or(theme.foreground, |kind| provider_color(kind, theme));
        let mut row = div().flex().gap(dp(GAP));
        let mut legend = Vec::new();
        let mut statuses = Vec::new();
        for (index, member) in pool.columns.iter().enumerate() {
            let account = &member.account;
            let color = (account.accent.as_deref().and_then(parse_hex)).unwrap_or(own);
            let spot = Spot::Segment(id.to_owned(), account.key.clone());
            let Some(limit) = &member.window else {
                let capped = pool.kind == "monthly" && account.limits["zeroSpendCap"] == true;
                row = row.child(no_window(account, capped, look, theme));
                continue;
            };
            let refill = (pool.refills.iter()).any(|refill| refill.account == account.key);
            let refill = if refill { member.refill } else { 0. };
            let segment = div()
                .id(gpui_kit::ElementId::Name(
                    format!("{id}/{}", account.key).into(),
                ))
                .relative()
                .flex_none()
                .w(px(look.width))
                .h(dp(if look.roomy { 32. } else { 20. }))
                .rounded(dp(6.))
                .child(bar(limit, refill, color, look, theme))
                .child(if look.roomy {
                    segment_text(account, limit, look, theme)
                } else {
                    number(index, theme).absolute().inset_0()
                });
            row = row.child(self.opens_popover(segment, spot.clone(), theme, cx));
            if !look.roomy {
                let line = legend_row(index, member, limit, (color, look), theme);
                let line = line.id(gpui_kit::ElementId::Name(
                    format!("{id}/{}/legend", account.key).into(),
                ));
                legend.push(self.opens_popover(line, spot, theme, cx));
            }
            let redeem = self
                .limits
                .redeems
                .get(&(id.to_owned(), account.key.clone()));
            let status = redeem.and_then(|redeem| {
                if redeem.busy {
                    Some(t("Using reset credit…").to_owned())
                } else {
                    redeem.status.clone()
                }
            });
            statuses.extend(status.map(|status| {
                note("", theme)
                    .flex()
                    .gap_1()
                    .child(name(account, theme))
                    .child(status)
            }));
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap_1()
            .child(row)
            .children(legend)
            .children(statuses)
    }

    /// Makes `control` open a popover: resting on it for a moment, or at once by a press.
    fn opens_popover(
        &self,
        control: Stateful<Div>,
        spot: Spot,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let open = (self.limits.popover.as_ref()).filter(|open| open.spot == spot);
        let place = open.map_or_else(Rc::default, |open| open.control.clone());
        let ring = dialog::focus_ring(theme);
        let edge = widgets::fade(theme.border, 1.);
        let seen = place.clone();
        let (hovered, pressed) = ((spot.clone(), place.clone()), (spot, place));
        control
            .cursor_pointer()
            .tab_index(0)
            .focus_visible(move |style| style.shadow(vec![ring]))
            .when(open.is_some(), |control| {
                control.shadow(vec![gpui_kit::BoxShadow {
                    color: edge,
                    spread_radius: px(1.),
                    ..dialog::focus_ring(theme)
                }])
            })
            .child(
                canvas(move |bounds, _, _| seen.set(bounds), |_, (), _, _| {})
                    .absolute()
                    .inset_0(),
            )
            .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                let (spot, place) = &hovered;
                if *over {
                    this.rest_on(spot.clone(), place.clone(), cx);
                } else {
                    this.leave(cx);
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                let (spot, place) = &pressed;
                this.limits.hover = None;
                let open = (this.limits.popover.take()).filter(|open| open.spot == *spot);
                if !open.as_ref().is_some_and(|open| open.pinned) {
                    this.limits.popover = Some(Popover {
                        spot: spot.clone(),
                        control: place.clone(),
                        pinned: true,
                        revealed: open.is_some_and(|open| open.revealed),
                    });
                }
                cx.notify();
            }))
    }

    fn rest_on(&mut self, spot: Spot, control: Rc<Cell<Bounds<Pixels>>>, cx: &mut Context<Self>) {
        if self
            .limits
            .popover
            .as_ref()
            .is_some_and(|open| open.spot == spot)
        {
            self.limits.hover = None;
            return;
        }
        self.limits.hover = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.limits.hover = None;
                this.limits.popover = Some(Popover {
                    spot,
                    control,
                    pinned: false,
                    revealed: false,
                });
                cx.notify();
            });
        }));
    }

    fn leave(&mut self, cx: &mut Context<Self>) {
        if !self
            .limits
            .popover
            .as_ref()
            .is_some_and(|open| !open.pinned)
        {
            self.limits.hover = None;
            return;
        }
        self.limits.hover = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LEAVE_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                this.limits.close_popover();
                cx.notify();
            });
        }));
    }

    /// `ExternalUsageInfo`.
    fn link_info(&self, link: &Link, theme: &Theme, cx: &Context<Self>) -> Stateful<Div> {
        let hover = theme.accent;
        let button = div()
            .id(gpui_kit::ElementId::Name(
                format!("usage-link-{}", link.url).into(),
            ))
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size_5()
            .rounded(dp(6.))
            .hover(move |style| style.bg(hover))
            .child(icon("info", dp(14.), theme.muted_foreground));
        self.opens_popover(button, Spot::Link(link.url.clone()), theme, cx)
    }

    fn popover(
        &self,
        data: &Data,
        show_used: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let open = self.limits.popover.as_ref()?;
        let (content, corner, own, offset) = match &open.spot {
            Spot::Segment(pool, account) => {
                let (pool, member) = data.member(pool, account)?;
                let at = (Anchor::TopCenter, Anchor::BottomCenter);
                let content = self.segment_details(open, pool, member, show_used, (theme, cx));
                (content?.p_4(), at.0, at.1, dp(-6.))
            }
            Spot::Link(url) => {
                let link = data.links.iter().find(|link| link.url == *url)?;
                let content = div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .w(dp(318.))
                    .gap(dp(6.))
                    .px_3()
                    .py_2()
                    .children(link.text())
                    .child(note(link.accounts.join(", "), theme))
                    .child(div().ml(dp(-8.)).child(manage(link, theme)));
                (content, Anchor::BottomLeft, Anchor::TopLeft, dp(4.))
            }
        };
        let content = content
            .id("usage-popover")
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.foreground)
            .on_hover(cx.listener(|this, over: &bool, _, cx| {
                if *over {
                    this.limits.hover = None;
                } else {
                    this.leave(cx);
                }
            }))
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_mouse_down_out(
                cx.listener(|this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    // A press on its own control is that control's to answer.
                    let inside = (this.limits.popover.as_ref())
                        .is_some_and(|open| open.control.get().contains(&event.position));
                    if !inside && this.limits.close_popover() {
                        cx.notify();
                    }
                }),
            );
        Some(
            deferred(
                anchored()
                    .attach(open.control.get(), corner)
                    .anchor(own)
                    .offset(point(px(0.), offset))
                    .child(crate::ui::popup(theme).child(content)),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// `SegmentPopover`.
    fn segment_details(
        &self,
        open: &Popover,
        pool: &Pool,
        member: &Member,
        show_used: bool,
        (theme, cx): (&Theme, &Context<Self>),
    ) -> Option<Div> {
        let now = self.limits.now;
        let (account, limit) = (&member.account, member.window.as_ref()?);
        let Spot::Segment(pool_id, account_key) = &open.spot else {
            return None;
        };
        let refill = |refill: &&Refill| refill.account == account.key && refill.restores > 0.;
        let refill = pool.refills.iter().find(refill);
        let part = || {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .pt(dp(10.))
                .border_t_1()
                .border_color(widgets::fade(theme.border, 0.6))
        };
        let email = account.email.as_ref().map(|email| {
            let hover = theme.foreground;
            let text = if open.revealed {
                email.clone()
            } else {
                redact(email)
            };
            div().flex().child(
                div()
                    .id("usage-popover-email")
                    .font_family(crate::prefs::mono_font())
                    .text_size(dp(11.))
                    .line_height(dp(16.5))
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(move |style| style.text_color(hover))
                    .child(text)
                    .tip(if open.revealed {
                        t("Click to hide email")
                    } else {
                        t("Click to reveal email")
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(open) = &mut this.limits.popover {
                            open.revealed = !open.revealed;
                        }
                        cx.notify();
                    })),
            )
        });
        let label = (account.name.clone()).unwrap_or_else(|| driver_label(&account.driver));
        let head = div()
            .flex()
            .flex_col()
            .gap(dp(2.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .line_height(dp(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .children(avatar(account, theme))
                    .child(div().min_w_0().truncate().child(label)),
            )
            .children(email);
        let places: Vec<&str> = (account.places.iter())
            .map(|(_, label)| label.as_str())
            .collect();
        let place = if places.is_empty() {
            (account.source.clone()).map(|source| detail(t("Via"), source, theme))
        } else {
            Some(detail(
                crate::i18n::meaning(0x2c5a_d323_3c36_87d6, "Signed in"),
                places.join(", "),
                theme,
            ))
        };
        let resets = limit.resets.as_ref().map(|at| {
            let mut text = time::upcoming(at);
            if let Some(left) = limit.resets_in(now, false) {
                text.push_str(" · ");
                text.push_str(&left);
            }
            detail(t("Resets"), text, theme)
        });
        let pace = limit.time_left(now).map(|left| {
            let share = displayed(left, show_used);
            let text = if show_used {
                tr!("{elapsed}% used by now", elapsed = share)
            } else {
                tr!("{timeLeft}% left by now", timeLeft = share)
            };
            detail(t("Even pace"), text, theme)
        });
        let restores = refill.map(|refill| {
            detail(
                t("Restores"),
                tr!("+{percent}% of pool", percent = refill.restores),
                theme,
            )
        });
        let share = format!("{}%", displayed(limit.left(), show_used));
        let key = (pool_id.clone(), account_key.clone());
        let credits =
            (account.redeem.as_ref().filter(|_| account.credits() > 0)).map(|(machine, input)| {
                let credits = limits::credits(&account.limits["resetCredits"], input, now);
                let rows = credits
                    .into_iter()
                    .map(|credit| self.credit_row(credit, *machine, &key, (theme, cx)));
                part()
                    .gap(dp(6.))
                    .text_color(theme.muted_foreground)
                    .children(rows)
            });
        Some(
            div()
                .flex()
                .flex_col()
                .w(dp(320.))
                .gap(dp(10.))
                .child(head)
                .child(
                    part()
                        .children(
                            account
                                .plan
                                .clone()
                                .map(|plan| detail(t("Plan"), plan, theme)),
                        )
                        .children(place),
                )
                .child(
                    part()
                        .child(detail(
                            if show_used { t("Used") } else { t("Left") },
                            share,
                            theme,
                        ))
                        .children(resets)
                        .children(pace)
                        .children(restores),
                )
                .children(credits),
        )
    }

    fn credit_row(
        &self,
        credit: Credit,
        machine: ServerKey,
        spot: &(String, String),
        (theme, cx): (&Theme, &Context<Self>),
    ) -> Div {
        let busy = self
            .limits
            .redeems
            .get(spot)
            .is_some_and(|redeem| redeem.busy);
        let may = self
            .session
            .read(cx)
            .machine(machine)
            .may("providers:manage");
        let label = if busy { t("Using…") } else { credit.action };
        let id = gpui_kit::ElementId::Name(format!("usage-credit-{}", credit.summary).into());
        let summary = credit.summary.clone();
        let button = (credit.count > 0).then(|| {
            let button = widgets::outline_button(id, None, label, true, theme);
            if busy || !may {
                return button.opacity(0.64).cursor_default();
            }
            let spot = spot.clone();
            button.on_click(cx.listener(move |this, _, window, cx| {
                this.limits.close_popover();
                this.limits.asked = Some(Asked {
                    spot: spot.clone(),
                    machine,
                    credit: credit.clone(),
                });
                window.focus(&this.limits.confirm.cancel, cx);
                cx.notify();
            }))
        });
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(tabular(div()).min_w_0().child(summary))
            .children(button)
    }

    /// `ResetCreditDialog`: redeeming spends a credit, so it is asked first.
    pub(super) fn credit_dialog(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let asked = self.limits.asked.as_ref()?;
        let confirm = Confirm {
            title: t("Use a reset credit?").into(),
            description: Some(asked.credit.description.clone().into()),
            action: Some(dialog::Action {
                label: t("Use credit"),
                destructive: false,
                small: false,
            }),
            other: None,
        };
        let (cancel, accept) = (cx.weak_entity(), cx.weak_entity());
        Some(dialog::render(
            &confirm,
            &self.limits.confirm,
            theme,
            move |window, cx| {
                let _ = cancel.update(cx, |this, cx| {
                    this.limits.asked = None;
                    window.focus(&this.focus, cx);
                    cx.notify();
                });
            },
            move |window, cx| {
                let _ = accept.update(cx, |this, cx| {
                    window.focus(&this.focus, cx);
                    this.redeem(cx);
                });
            },
        ))
    }

    fn redeem(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let Some(Asked {
            spot,
            machine,
            credit,
        }) = self.limits.asked.take()
        else {
            return;
        };
        if !self
            .session
            .read(cx)
            .machine(machine)
            .may("providers:manage")
        {
            return;
        }
        let busy = Redeem {
            busy: true,
            status: None,
        };
        self.limits.redeems.insert(spot.clone(), busy);
        let view = cx.entity().downgrade();
        self.session.update(cx, |session, cx| {
            session.rpc_on(
                machine,
                "provider.consumeResetCredit",
                credit.input,
                cx,
                move |_, result, cx| {
                    let status = match result {
                        Ok(value) => match value["warning"].as_str() {
                            Some(warning) => warning.to_owned(),
                            None => outcome(value["outcome"].as_str().unwrap_or_default()).into(),
                        },
                        Err(error) if error.is_empty() => {
                            t("Could not use the reset credit.").to_owned()
                        }
                        Err(error) => error,
                    };
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |view, cx| {
                            let done = Redeem {
                                busy: false,
                                status: Some(status),
                            };
                            view.limits.redeems.insert(spot, done);
                            cx.notify();
                        });
                    });
                },
            );
        });
    }
}

/// `OUTCOME_TEXT`.
fn outcome(outcome: &str) -> &'static str {
    match outcome {
        "nothingToReset" => t("Nothing to reset right now."),
        "noCredit" => t("No reset credit left."),
        "alreadyRedeemed" => t("That credit was already redeemed."),
        _ => t("Reset applied. Your windows have cleared."),
    }
}

/// The page's sections, read from the machines.
struct Data {
    agents: Vec<Agent>,
    quotas: Vec<(String, Vec<serde_json::Value>)>,
    links: Vec<Link>,
    notices: Vec<String>,
}

impl Data {
    fn is_empty(&self) -> bool {
        self.agents.is_empty()
            && self.quotas.is_empty()
            && self.links.is_empty()
            && self.notices.is_empty()
    }

    fn member(&self, pool: &str, account: &str) -> Option<(&Pool, &Member)> {
        let (driver, id) = pool.split_once('/')?;
        let agent = self.agents.iter().find(|agent| agent.driver == driver)?;
        let pool = agent.pools.iter().find(|pool| pool.id == id)?;
        let member = (pool.columns.iter()).find(|member| member.account.key == account)?;
        Some((pool, member))
    }

    fn holds(&self, spot: &Spot) -> bool {
        match spot {
            Spot::Segment(pool, account) => {
                (self.member(pool, account)).is_some_and(|(_, member)| member.window.is_some())
            }
            Spot::Link(url) => self.links.iter().any(|link| link.url == *url),
        }
    }
}

/// `rounded-xl border p-4`.
fn card(theme: &Theme) -> Div {
    div()
        .p_4()
        .rounded(crate::theme::radius_xl())
        .border_1()
        .border_color(theme.border)
}

/// The column of an account without this window: empty, or dashed where it may spend nothing.
fn no_window(account: &Account, capped: bool, look: &Look, theme: &Theme) -> Div {
    let cell = div()
        .flex_none()
        .w(px(look.width))
        .h(dp(if look.roomy { 32. } else { 20. }));
    if !capped {
        return cell;
    }
    cell.flex()
        .items_center()
        .gap(dp(6.))
        .overflow_hidden()
        .rounded(dp(6.))
        .border_1()
        .border_dashed()
        .border_color(theme.border)
        .whitespace_nowrap()
        .text_color(theme.muted_foreground)
        .map(|cell| {
            if look.roomy {
                cell.px_2()
                    .text_xs()
                    .line_height(dp(16.))
                    .child(name(account, theme).text_color(theme.muted_foreground))
            } else {
                cell.justify_center()
                    .text_size(dp(10.))
                    .line_height(dp(14.))
            }
        })
        .child(t("$0 cap"))
}

/// What a roomy segment says over its bar. An account alone repeats the headline, so it has
/// neither name nor share.
fn segment_text(account: &Account, limit: &Limit, look: &Look, theme: &Theme) -> Div {
    let share = format!("{}%", displayed(limit.left(), look.show_used));
    let named = look.named.then(|| {
        [
            name(account, theme),
            tabular(div())
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .child(share),
        ]
    });
    let resets = resets(account, limit, look.now, theme).map(|resets| {
        div().flex().flex_1().min_w_0().justify_end().child(
            resets
                .min_w_0()
                .overflow_hidden()
                .px(dp(6.))
                .py(dp(2.))
                .rounded(dp(4.))
                .bg(theme.background.opacity(0.85)),
        )
    });
    div()
        .relative()
        .flex()
        .size_full()
        .min_w_0()
        .items_center()
        .gap(dp(6.))
        .overflow_hidden()
        .px_2()
        .text_xs()
        .line_height(dp(16.))
        .children(named.into_iter().flatten())
        .children(resets)
}

/// A segment's number, in the bar and in the legend.
fn number(index: usize, theme: &Theme) -> Div {
    tabular(div())
        .flex()
        .items_center()
        .justify_center()
        .text_size(dp(10.))
        .line_height(dp(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground.opacity(0.8))
        .child((index + 1).to_string())
}

/// `LegendRow`: `Button variant="ghost" size="compact"`.
fn legend_row(
    index: usize,
    member: &Member,
    limit: &Limit,
    (color, look): (Hsla, &Look),
    theme: &Theme,
) -> Div {
    let hover = theme.accent;
    let resets = resets(&member.account, limit, look.now, theme)
        .map(|resets| resets.text_color(theme.muted_foreground));
    div()
        .relative()
        .flex()
        .items_center()
        .gap(dp(6.))
        .h(dp(28.))
        .px_2()
        .rounded(crate::theme::radius())
        .text_sm()
        .line_height(dp(20.))
        .hover(move |style| style.bg(hover))
        .child(
            number(index, theme)
                .flex_none()
                .size_4()
                .rounded(dp(4.))
                .bg(color.opacity(0.35)),
        )
        .child(name(&member.account, theme))
        .child(
            tabular(div())
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .child(format!("{}%", displayed(limit.left(), look.show_used))),
        )
        .child(div().flex_1())
        .children(resets)
}

/// `LimitNotices`: `Alert variant="warning"`.
fn notices(notices: &[String], theme: &Theme) -> Option<Div> {
    let tint = if theme.is_dark() { 0.16 } else { 0.08 };
    (!notices.is_empty()).then(|| {
        div()
            .flex()
            .items_start()
            .gap_2()
            .px(dp(14.))
            .py_3()
            .rounded(crate::theme::radius_xl())
            .border_1()
            .border_color(theme.warning.opacity(0.32))
            .bg(theme.warning.opacity(tint))
            .text_sm()
            .line_height(dp(20.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.warning_foreground)
            .child(div().mt(dp(2.)).flex_none().child(icon(
                "triangle-alert",
                dp(16.),
                theme.warning,
            )))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(dp(2.))
                    .children(notices.iter().map(|notice| div().child(notice.clone()))),
            )
    })
}
