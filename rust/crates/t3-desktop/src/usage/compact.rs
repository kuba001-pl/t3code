//! What is left of one provider's subscriptions, in a few lines (`UsageLimitsBannerBody`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Div, FontWeight, Hsla, InteractiveElement, ParentElement, StatefulInteractiveElement, Styled,
    div, relative,
};
use serde_json::Value;

use super::limits::{self, Account, Place, Window};
use super::{PROVIDERS, driver_of, limits_view, provider_color, tabular};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Machine;
use crate::settings::pages::providers::{driver_label, parse_hex};
use crate::settings::pages::source_control::redact;
use crate::theme::Theme;
use crate::ui::{Tipped as _, link};

/// The accounts one provider has on a machine, as they were when they were asked for.
pub struct Report {
    driver: String,
    accounts: Vec<Account>,
    notices: Vec<String>,
    pub now: i64,
}

fn place<'a>(machine: &'a Machine, driver: &str) -> Place<'a> {
    let sources = machine.server_config["usageLimitSources"].as_array();
    let sources = sources.into_iter().flatten().map(|source| {
        let mut source = source.clone();
        if let Some(accounts) = source["accounts"].as_array_mut() {
            accounts.retain(|account| account["driver"] == driver);
        }
        source
    });
    let providers = machine.providers.iter();
    Place {
        key: machine.key,
        label: machine.environment_label(),
        providers: providers.filter(|entry| entry.driver == driver).collect(),
        sources: sources.collect(),
    }
}

/// `hasProviderUsageLimits`: a hub that could not be read may lead to any provider.
pub fn offered(machine: &Machine, driver: &str) -> bool {
    let native = machine.providers.iter().any(|provider| {
        provider.driver == driver
            && provider.enabled
            && provider.installed
            && provider.availability.as_deref() != Some("unavailable")
            && provider
                .extra
                .get("usageLimits")
                .is_some_and(Value::is_object)
    });
    let sources = machine.server_config["usageLimitSources"].as_array();
    native
        || sources.into_iter().flatten().any(|source| {
            let accounts = source["accounts"].as_array();
            let unreadable = source["kind"] == "cliproxy"
                && source["error"].is_string()
                && accounts.is_none_or(Vec::is_empty);
            unreadable || accounts.is_some_and(|all| all.iter().any(|one| one["driver"] == driver))
        })
}

impl Report {
    /// `collectProviderUsageLimits`.
    pub fn of(machine: &Machine, driver: &str, now: i64) -> Option<Self> {
        if !offered(machine, driver) {
            return None;
        }
        let places = [place(machine, driver)];
        Some(Self {
            driver: driver.to_owned(),
            accounts: limits::accounts(&places),
            notices: limits::notices(&places),
            now,
        })
    }

    fn name(&self, account: &Account) -> String {
        let driver = driver_label(&self.driver);
        let name = account.name.clone().filter(|name| {
            let name = name.to_lowercase();
            name != driver.to_lowercase() && name != self.driver.to_lowercase()
        });
        let own = match (&name, &account.email) {
            (Some(name), _) => format!("{driver} · {name}"),
            (None, Some(email)) if account.places.is_empty() => redact(email),
            _ => driver.to_owned(),
        };
        match &account.plan {
            Some(plan) => format!("{own} · {plan}"),
            None => own,
        }
    }

    pub fn summary(&self) -> String {
        match &*self.accounts {
            [account] => self.name(account),
            all => tr!("{count} accounts", count = all.len()),
        }
    }

    /// `surface` shows through the gap around the line of even spending.
    pub fn body(&self, show_used: bool, surface: Hsla, theme: &Theme) -> Div {
        let kind = (PROVIDERS.into_iter()).find(|kind| driver_of(kind) == self.driver);
        let own = kind.map_or(theme.foreground, |kind| provider_color(kind, theme));
        let several = self.accounts.len() > 1;
        let accounts = self.accounts.iter().enumerate().map(|(index, account)| {
            let color = (account.accent.as_deref().and_then(parse_hex)).unwrap_or(own);
            let windows = limits::ordered(account, self.now);
            let page = account.limits["externalUsage"]["url"].as_str();
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap_1()
                .when(several, |card| {
                    card.child(
                        div()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(self.name(account)),
                    )
                })
                .child(div().flex().flex_col().gap(dp(2.)).children(
                    (windows.iter().enumerate()).map(|(at, window)| {
                        self.row(index * 100 + at, window, color, show_used, surface, theme)
                    }),
                ))
                .children(page.map(|url| {
                    let url = url.to_owned();
                    div().flex().child(
                        link(
                            format!("limits-manage-{index}"),
                            t("Manage usage"),
                            false,
                            theme,
                        )
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
                }))
        });
        let notices = (self.notices.iter()).map(|notice| {
            div()
                .text_color(theme.muted_foreground)
                .child(notice.clone())
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .pt_1()
            .pb(dp(6.))
            .pr_2()
            .children(accounts)
            .children(notices)
    }

    fn row(
        &self,
        id: usize,
        window: &Window,
        color: Hsla,
        show_used: bool,
        surface: Hsla,
        theme: &Theme,
    ) -> Div {
        let shown = |left: f64| if show_used { 100. - left } else { left };
        let left = window.left();
        let time_left = window.time_left(self.now);
        let resets = window.resets_text(self.now);
        let headline = match (show_used, time_left) {
            (true, Some(time_left)) => tr!(
                "{used}% used · {timeLeft}% of the window left",
                used = shown(left),
                timeLeft = time_left
            ),
            (true, None) => tr!("{used}% used", used = shown(left)),
            (false, Some(time_left)) => tr!(
                "{remaining}% left · {timeLeft}% of the window left",
                remaining = left,
                timeLeft = time_left
            ),
            (false, None) => tr!("{remaining}% left", remaining = left),
        };
        let mut says = Vec::new();
        if time_left.is_some() {
            says.push(t("The line is where even spending would be.").into());
        }
        if let Some(at) = &window.resets {
            let at = crate::time::upcoming(at);
            says.push(match &resets {
                Some(in_time) => tr!(
                    "Resets {resetsAt} · {resetsIn}",
                    resetsAt = at,
                    resetsIn = in_time
                ),
                None => tr!("Resets {resetsAt}", resetsAt = at),
            });
        }
        let tick = time_left.map(|left| {
            div()
                .absolute()
                .top(dp(4.))
                .bottom(dp(4.))
                .left(dp(3.))
                .right(dp(3.))
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(relative(shown(left) as f32 / 100.))
                        .ml(dp(-3.))
                        .w(dp(6.))
                        .flex()
                        .justify_center()
                        .bg(surface)
                        .child(div().h_full().w(dp(2.)).rounded_full().bg(theme.foreground)),
                )
        });
        let track = |color: Hsla| {
            div()
                .absolute()
                .left_0()
                .top(dp(6.))
                .bottom(dp(6.))
                .rounded_full()
                .bg(color)
        };
        let pace = window.pace(self.now);
        div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .w(dp(144.))
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(window.label.clone()),
                    )
                    .child(
                        tabular(div())
                            .ml_auto()
                            .flex_none()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(if show_used {
                                tr!("{used}% used", used = shown(left))
                            } else {
                                tr!("{remaining}% left", remaining = left)
                            }),
                    ),
            )
            .child(
                div()
                    .id(("limits-window", id))
                    .relative()
                    .flex_1()
                    .min_w(dp(48.))
                    .h_6()
                    .child(track(theme.muted).right_0())
                    .child(track(color).w(relative(shown(left) as f32 / 100.)))
                    .children(tick)
                    .tip_lines(headline, says),
            )
            .child(
                tabular(div())
                    .flex()
                    .flex_none()
                    .w(dp(132.))
                    .items_center()
                    .gap_2()
                    .text_color(theme.muted_foreground)
                    .children(pace.map(|pace| {
                        limits_view::pace_icon(pace, format!("limits-pace-{id}"), theme)
                    }))
                    .child(div().ml_auto().flex_none().children(resets)),
            )
    }
}
