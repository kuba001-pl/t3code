//! The first-run Welcome page (`/welcome`, `WelcomePage.tsx` + `welcomePage.logic.ts`): the
//! agents on this computer, the agents to add, and Start. Setting an agent up happens in
//! Settings > Providers here; the web's inline install / sign-in steps are not ported.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Div, EventEmitter, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window,
    div,
};
use serde_json::Value;
use t3_client::t3_protocol::config::ServerProvider;
use t3_client::t3_protocol::shell::ServerKey;

use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::settings::widgets::{fade, outline_button};
use crate::theme::{Theme, radius};
use crate::ui::{driver_icon, icon, theme};

mod projects;

const PRIVACY_POLICY_URL: &str = "https://t3.codes/privacy-policy";
/// Claude Code, Codex and Antigravity head the page in this order, whatever their state.
const FIRST_CLASS: [&str; 3] = ["claudeAgent", "codex", "antigravity"];
/// Dev servers register this always-ready agent; it waits under More agents.
const DEV_REPLAY: &str = "devReplay";

pub enum WelcomeEvent {
    /// Start: the page is done and the app opens, in the first imported project if there is one.
    Done(Option<(ServerKey, String)>),
    /// A row's action: Settings > Providers.
    OpenSettings(&'static str),
}

impl EventEmitter<WelcomeEvent> for WelcomeView {}

pub struct WelcomeView {
    session: gpui_kit::Entity<Session>,
    /// `null` until the checks finish (then opened when nothing was found), like the web's.
    more_open: Option<bool>,
    scroll: ScrollHandle,
    projects: projects::Projects,
    list_scroll: ScrollHandle,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AgentState {
    Ready,
    SignIn,
    Attention,
    Disabled,
    Checking,
    Install,
}

/// `welcomeAgentState` with `getOnboardingProviderState`.
fn agent_state(provider: &ServerProvider, settings: &Value) -> AgentState {
    if provider.availability.as_deref() == Some("unavailable") {
        return AgentState::Attention;
    }
    let instance = &settings["providerInstances"][provider.instance_id.as_str()];
    if instance["enabled"] == Value::Bool(false) {
        return AgentState::Disabled;
    }
    if !provider.enabled || provider.status_str() == "disabled" {
        return AgentState::Disabled;
    }
    if !provider.installed
        && provider.status_str() == "warning"
        && provider.auth.status == "unknown"
    {
        return if provider.driver == "acpRegistry" {
            AgentState::Attention
        } else {
            AgentState::Checking
        };
    }
    if !provider.installed {
        return AgentState::Install;
    }
    if provider.auth.status == "unauthenticated" {
        return AgentState::SignIn;
    }
    if provider.status_str() == "ready" {
        let broken = provider
            .extra
            .get("compatibilityAdvisory")
            .and_then(|a| a["status"].as_str())
            == Some("broken");
        return if broken {
            AgentState::Attention
        } else {
            AgentState::Ready
        };
    }
    AgentState::Attention
}

trait StatusStr {
    fn status_str(&self) -> String;
}

impl StatusStr for ServerProvider {
    fn status_str(&self) -> String {
        serde_json::to_value(self.status)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default()
    }
}

pub fn agent_name(provider: &ServerProvider) -> String {
    provider
        .display_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| provider.instance_id.clone())
}

struct Groups<'a> {
    checking: bool,
    ready_count: usize,
    first_class: Vec<&'a ServerProvider>,
    found: Vec<&'a ServerProvider>,
    available: Vec<&'a ServerProvider>,
}

/// `groupWelcomeAgents`.
fn group<'a>(providers: &'a [ServerProvider], settings: &Value, loaded: bool) -> Groups<'a> {
    let first_class: Vec<&ServerProvider> = FIRST_CLASS
        .iter()
        .filter_map(|driver| {
            providers
                .iter()
                .find(|p| p.instance_id.as_str() == *driver && p.driver == *driver)
                .or_else(|| providers.iter().find(|p| p.driver == *driver))
        })
        .collect();
    let mut found = Vec::new();
    let mut available = Vec::new();
    let mut checking = !loaded;
    let mut ready_count = 0;
    for provider in providers {
        let state = agent_state(provider, settings);
        let dev_replay = provider.instance_id.as_str() == DEV_REPLAY;
        if state == AgentState::Ready && !dev_replay {
            ready_count += 1;
        }
        if state == AgentState::Checking {
            checking = true;
        }
        if first_class.iter().any(|p| std::ptr::eq(*p, provider)) {
            continue;
        }
        let order = match state {
            AgentState::Ready => Some(0),
            AgentState::SignIn => Some(1),
            AgentState::Attention => Some(2),
            _ => None,
        };
        match order {
            Some(order) if !dev_replay => found.push((order, provider)),
            _ => available.push(provider),
        }
    }
    let name = |p: &ServerProvider| agent_name(p).to_lowercase();
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| name(a.1).cmp(&name(b.1))));
    available.sort_by_key(|p| name(p));
    Groups {
        checking,
        ready_count,
        first_class,
        found: found.into_iter().map(|(_, p)| p).collect(),
        available,
    }
}

/// The first-run decision (`resolveFirstRunDecision`, simplified to what this client knows): the
/// page shows once, on a computer with no projects and at most one thread.
pub fn is_fresh_workspace(session: &Session) -> bool {
    session.shell.projects.is_empty() && session.shell.threads.len() <= 1
}

pub fn onboarding_completed(cx: &mut App) -> bool {
    !crate::settings::store::client_value("onboardingCompletedAt", cx).is_null()
}

pub fn complete_onboarding(cx: &mut App) {
    crate::settings::store::set_client(
        vec![(
            "onboardingCompletedAt".into(),
            Value::String(crate::time::iso_from_ms(crate::time::now_ms())),
        )],
        cx,
    );
}

impl WelcomeView {
    pub fn new(session: gpui_kit::Entity<Session>, cx: &mut Context<Self>) -> Self {
        cx.observe(&session, |this, _, cx| {
            this.follow_landing(cx);
            cx.notify();
        })
        .detach();
        let server = session.read(cx).key;
        Self {
            session,
            more_open: None,
            scroll: ScrollHandle::new(),
            projects: projects::Projects::new(server, false, None),
            list_scroll: ScrollHandle::new(),
        }
    }
}

/// `Button size="xs"`: 24px, text-xs, `px-[7px]` inside a 1px border, primary or outline.
fn xs_button(
    id: impl Into<SharedString>,
    label: &'static str,
    primary: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<Div> {
    let id: SharedString = id.into();
    if !primary {
        return outline_button(id, None, label, true, theme);
    }
    let hover = theme.primary_hover;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(dp(24.))
        .px(dp(7.))
        .rounded(radius())
        .border_1()
        .border_color(theme.primary)
        .bg(theme.primary)
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.primary_foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(label)
}

/// `WelcomeSection`: a label on the left, its rows on the right.
fn band(title: &'static str, rows: impl IntoElement, theme: &Theme) -> Div {
    div()
        .flex()
        .gap_x_10()
        .py_4()
        .border_b_1()
        .border_color(fade(theme.border, 0.6))
        .child(
            div()
                .w(dp(96.))
                .flex_none()
                .text_sm()
                .line_height(dp(40.))
                .text_color(theme.muted_foreground)
                .child(title),
        )
        .child(div().flex_1().min_w_0().child(rows))
}

/// `RowIcon`: a 20px muted slot.
fn row_icon(child: impl IntoElement, theme: &Theme) -> Div {
    div()
        .text_color(theme.muted_foreground)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(20.))
        .child(child)
}

/// What `AgentRow` says of an agent that is not ready.
fn agent_detail(provider: &ServerProvider, needs_attention: bool) -> String {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let advisory = provider.extra.get("compatibilityAdvisory");
    let broken = advisory
        .filter(|advisory| advisory["status"] == "broken")
        .and_then(|advisory| text(&advisory["message"]));
    let unavailable = provider.extra.get("unavailableReason").and_then(text);
    let (headline, _) = crate::settings::pages::providers::summary(Some(provider), true);
    if needs_attention {
        return (unavailable.or(broken))
            .or_else(|| provider.message.clone())
            .unwrap_or(headline);
    }
    broken.unwrap_or(headline)
}

/// `ReadyMark`.
fn ready_mark(theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(dp(6.))
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.success_foreground)
        .child(icon("check", dp(14.), theme.success_foreground))
        .child(t("Ready"))
}

impl WelcomeView {
    fn open_providers(&self, cx: &mut Context<Self>) {
        if self.may_leave(cx) {
            cx.emit(WelcomeEvent::OpenSettings("/settings/providers"));
        }
    }

    fn settings_action(
        &self,
        provider: &ServerProvider,
        label: &'static str,
        primary: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        xs_button(
            format!("welcome-{}-{label}", provider.instance_id.as_str()),
            label,
            primary,
            theme,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.open_providers(cx);
        }))
        .into_any_element()
    }

    /// `AgentRowLayout`.
    fn row(
        provider: &ServerProvider,
        detail: Option<String>,
        trailing: Option<AnyElement>,
        compact: bool,
        theme: &Theme,
    ) -> Div {
        div()
            .flex()
            .items_center()
            .gap_3()
            .when(compact, |row| row.min_h(dp(36.)))
            .when(!compact, |row| row.min_h(dp(40.)).py_1())
            .child(row_icon(
                driver_icon(&provider.driver, dp(if compact { 16. } else { 18. }), theme),
                theme,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .line_height(dp(20.))
                            .text_color(theme.foreground)
                            .when(!compact, |name| name.font_weight(FontWeight::MEDIUM))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(agent_name(provider)),
                    )
                    .children(detail.map(|detail| {
                        div()
                            .text_xs()
                            .line_height(dp(19.5))
                            .min_h(dp(19.5))
                            .text_color(theme.muted_foreground)
                            .line_clamp(2)
                            .text_ellipsis()
                            .child(detail)
                    })),
            )
            .children(trailing)
    }

    /// One action per agent in the found list and the grid (`actionFor`).
    fn action_for(
        &self,
        provider: &ServerProvider,
        state: AgentState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match state {
            AgentState::Disabled => xs_button(
                format!("welcome-turn-on-{}", provider.instance_id.as_str()),
                t("Turn on"),
                false,
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.open_providers(cx);
            }))
            .into_any_element(),
            AgentState::SignIn => self.settings_action(
                provider,
                crate::i18n::meaning(0xd2c6_0c72_dce5_6502, "Sign in"),
                false,
                theme,
                cx,
            ),
            AgentState::Attention => self.settings_action(provider, t("Details"), false, theme, cx),
            _ => self.settings_action(provider, t("Set up"), false, theme, cx),
        }
    }
}

impl Render for WelcomeView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let session = self.session.read(cx);
        let machine = session.machine(self.projects.server);
        let settings = machine.server_settings.clone();
        let providers = machine.providers.clone();
        let environment_label = machine.environment_label().to_owned();
        let telemetry_off = machine.telemetry_off();
        let loaded = !providers.is_empty();
        let groups = group(&providers, &settings, loaded);
        if self.more_open.is_none()
            && !groups.checking
            && groups.found.is_empty()
            && groups.first_class.is_empty()
        {
            self.more_open = Some(true);
        }
        let more_open = self.more_open.unwrap_or(false);
        let agent_ready = groups.ready_count > 0;
        let to_set_up: Vec<&ServerProvider> = groups
            .first_class
            .iter()
            .copied()
            .filter(|p| agent_state(p, &settings) != AgentState::Ready)
            .collect();
        let border = fade(theme.border, 0.6);

        let (bright, muted) = if agent_ready {
            (
                t("You're set.").to_owned(),
                tr!("{count} agents ready.", count = groups.ready_count),
            )
        } else {
            (
                t("Set up your agents.").to_owned(),
                t("Install, sign in, paste a code.").to_owned(),
            )
        };
        let headline = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(dp(6.))
                    .text_size(dp(24.))
                    .font_features(crate::prefs::tight())
                    .line_height(dp(32.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(div().text_color(theme.foreground).child(bright))
                    .child(div().text_color(theme.muted_foreground).child(muted)),
            )
            .when(to_set_up.len() > 1, |row| {
                row.child(
                    outline_button("welcome-set-up-all", None, t("Set up all"), false, &theme)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_providers(cx);
                        })),
                )
            });

        let mut rows: Vec<AnyElement> = Vec::new();
        for provider in &groups.first_class {
            let state = agent_state(provider, &settings);
            let primary = to_set_up
                .first()
                .is_some_and(|p| std::ptr::eq(*p, *provider));
            let (detail, trailing): (Option<AnyElement>, Option<AnyElement>) = match state {
                AgentState::Ready => (
                    Some(
                        ready_mark(&theme)
                            .children(
                                provider
                                    .auth
                                    .extra
                                    .get("label")
                                    .and_then(Value::as_str)
                                    .map(|label| {
                                        div().child(format!("· {label}")).into_any_element()
                                    }),
                            )
                            .into_any_element(),
                    ),
                    None,
                ),
                AgentState::Checking => {
                    (Some(div().child(t("Checking…")).into_any_element()), None)
                }
                AgentState::Attention => (
                    Some(div().child(agent_detail(provider, true)).into_any_element()),
                    Some(self.settings_action(provider, t("Details"), false, &theme, cx)),
                ),
                _ => (
                    Some(div().child(t("Not set up")).into_any_element()),
                    Some(self.settings_action(provider, t("Set up"), primary, &theme, cx)),
                ),
            };
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_h(dp(40.))
                    .py_1()
                    .child(row_icon(
                        driver_icon(&provider.driver, dp(18.), &theme),
                        &theme,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(agent_name(provider)),
                            )
                            .children(detail.map(|detail| {
                                div()
                                    .text_xs()
                                    .line_height(dp(19.5))
                                    .min_h(dp(19.5))
                                    .text_color(theme.muted_foreground)
                                    .child(detail)
                            })),
                    )
                    .children(trailing)
                    .into_any_element(),
            );
        }
        for provider in &groups.found {
            let state = agent_state(provider, &settings);
            let detail = match state {
                AgentState::Ready | AgentState::Checking => None,
                _ => Some(agent_detail(
                    provider,
                    matches!(state, AgentState::Attention),
                )),
            };
            let trailing = match state {
                AgentState::Ready => ready_mark(&theme).into_any_element(),
                _ => self.action_for(provider, state, &theme, cx),
            };
            rows.push(
                Self::row(provider, detail, Some(trailing), false, &theme).into_any_element(),
            );
        }
        if groups.checking && groups.first_class.is_empty() && groups.found.is_empty() {
            rows.push(
                div()
                    .text_sm()
                    .line_height(dp(40.))
                    .text_color(theme.muted_foreground)
                    .child(tr!("Checking {}…", _ = environment_label))
                    .into_any_element(),
            );
        }
        let lists_agents = !groups.first_class.is_empty() || !groups.found.is_empty();
        let trigger_hover = theme.foreground;
        let trigger =
            div()
                .id("welcome-more")
                .group("welcome-more")
                .flex()
                .items_center()
                .gap_3()
                .min_h(dp(40.))
                .w_full()
                .rounded(dp(6.))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.more_open = Some(!more_open);
                    cx.notify();
                }))
                .child(row_icon(
                    icon("plus", dp(16.), theme.muted_foreground),
                    &theme,
                ))
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(if lists_agents {
                            theme.muted_foreground
                        } else {
                            theme.foreground
                        })
                        .group_hover("welcome-more", move |style| style.text_color(trigger_hover))
                        .child(if lists_agents {
                            t("Add more agents")
                        } else {
                            t("Set up an agent")
                        }),
                )
                .when(!more_open, |trigger| {
                    // `opacity-60 grayscale`.
                    trigger.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .opacity(0.6)
                            .children(
                                groups.available.iter().take(6).map(|p| {
                                    crate::ui::driver_icon_gray(&p.driver, dp(14.), &theme)
                                }),
                            )
                            .child(crate::ui::driver_icon_gray("acpRegistry", dp(14.), &theme)),
                    )
                })
                .child(div().flex_1())
                .child(
                    icon(
                        if more_open {
                            "chevron-up"
                        } else {
                            "chevron-down"
                        },
                        dp(16.),
                        theme.muted_foreground,
                    )
                    .flex_none(),
                );
        rows.push(trigger.into_any_element());
        if more_open {
            let cells: Vec<AnyElement> = groups
                .available
                .iter()
                .map(|provider| {
                    let state = agent_state(provider, &settings);
                    let trailing = match state {
                        AgentState::Ready => ready_mark(&theme).into_any_element(),
                        AgentState::Checking => div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(t("Checking…"))
                            .into_any_element(),
                        _ => self.action_for(provider, state, &theme, cx),
                    };
                    Self::row(provider, None, Some(trailing), true, &theme)
                        .w_full()
                        .into_any_element()
                })
                .collect();
            let mut grid = div().flex().flex_col();
            let mut cells = cells.into_iter();
            while let Some(left) = cells.next() {
                let right = cells.next();
                grid = grid.child(
                    div()
                        .flex()
                        .gap_x_8()
                        .child(div().flex_1().min_w_0().child(left))
                        .child(div().flex_1().min_w_0().children(right)),
                );
            }
            rows.push(grid.into_any_element());
            rows.push(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_h(dp(36.))
                    .child(row_icon(
                        driver_icon("acpRegistry", dp(16.), &theme),
                        &theme,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(t("More agents in the ACP Registry")),
                    )
                    .child(
                        xs_button("welcome-acp-browse", t("Browse"), false, &theme).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.open_providers(cx);
                            }),
                        ),
                    )
                    .into_any_element(),
            );
        }

        rows.extend(crate::cli_command::welcome_row(&theme, cx));
        let rows = div().flex().flex_col().children(rows);
        let section =
            div()
                .mt_10()
                .border_t_1()
                .border_color(border)
                .child(band(t("Agents"), rows, &theme));
        // Projects wait for an agent, unless Settings opened the page to import them.
        let projects_open = agent_ready || self.projects.review;
        let projects = projects_open.then(|| self.projects_section(&theme, cx));
        let start = self.start_state(projects_open, cx);
        let can_start = agent_ready && !start.importing;

        let start_hover = theme.foreground;
        let footer = div()
            .mt_6()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(fade(theme.muted_foreground, 0.6))
                    .when(projects_open, Styled::invisible)
                    .child(t("Projects · after your first agent is ready")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when(!agent_ready, |row| {
                        row.child(
                            div()
                                .id("welcome-start-without")
                                .text_base()
                                .line_height(dp(24.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.muted_foreground)
                                .cursor_pointer()
                                .hover(move |style| style.text_color(start_hover))
                                .when(start.importing, |link| link.opacity(0.64))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.start(projects_open, cx);
                                }))
                                .child(t("Start without an agent")),
                        )
                    })
                    .child({
                        let hover = theme.primary_hover;
                        // CSS fades the button as one picture (`disabled:opacity-64`).
                        let shade = |color: gpui_kit::Hsla| {
                            if can_start {
                                color
                            } else {
                                theme.background.blend(color.opacity(0.64))
                            }
                        };
                        div()
                            .id("welcome-start")
                            .flex()
                            .items_center()
                            .justify_center()
                            .h(dp(32.))
                            .px(dp(11.))
                            .rounded(radius())
                            .border_1()
                            .border_color(shade(theme.primary))
                            .bg(shade(theme.primary))
                            .text_sm()
                            .line_height(dp(20.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(shade(theme.primary_foreground))
                            .when(can_start, |button| {
                                button
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(hover))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.start(projects_open, cx);
                                    }))
                            })
                            .child(start.label)
                    }),
            );

        let link_color = fade(theme.muted_foreground, 0.7);
        let [mut privacy_before, privacy_link, privacy_after] = crate::i18n::around(
            if telemetry_off.is_some() {
                tr_pieces!("See the privacy policy.")
            } else {
                tr_pieces!(
                    "T3 Code collects pseudonymous product usage data to improve the app. To opt out, see the privacy policy."
                )
            },
        );
        if let Some(off) = telemetry_off {
            privacy_before = format!("{off} {privacy_before}");
        }
        let telemetry = div()
            .mt_auto()
            .pt_12()
            .flex()
            .flex_wrap()
            .text_size(dp(11.))
            .line_height(dp(17.875))
            .text_color(link_color)
            .child(privacy_before.trim_end().to_owned() + "\u{a0}")
            .child(
                div()
                    .id("welcome-privacy")
                    .underline()
                    .cursor_pointer()
                    .on_click(|_, _, cx| cx.open_url(PRIVACY_POLICY_URL))
                    .child(privacy_link),
            )
            .child(privacy_after);

        div()
            .id("welcome-scroll")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                div()
                    .mx_auto()
                    .flex()
                    .flex_col()
                    .min_h_full()
                    .w_full()
                    .max_w(dp(768.))
                    .px_6()
                    .pt_20()
                    .pb_8()
                    .child(headline)
                    .child(section)
                    .children(projects.flatten())
                    .child(footer)
                    .child(telemetry),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, driver: &str, name: &str, enabled: bool, ready: bool) -> ServerProvider {
        serde_json::from_value(serde_json::json!({
            "instanceId": id,
            "driver": driver,
            "displayName": name,
            "enabled": enabled,
            "installed": ready,
            "version": null,
            "status": if ready { "ready" } else if enabled { "warning" } else { "disabled" },
            "auth": { "status": "unknown" },
            "checkedAt": "2026-12-18T00:00:00.000Z",
            "models": [],
        }))
        .expect("provider")
    }

    #[test]
    fn groups_like_the_web() {
        let providers = vec![
            provider("codex", "codex", "Codex", false, false),
            provider("claudeAgent", "claudeAgent", "Claude", false, false),
            provider("pi", "pi", "Pi", false, false),
            provider("devReplay", "acpRegistry", "Replay (dev)", true, true),
            provider("fx", "fx", "fx", false, false),
            provider("antigravity", "antigravity", "Antigravity", false, false),
        ];
        let groups = group(&providers, &Value::Null, true);
        let names =
            |list: &[&ServerProvider]| list.iter().map(|p| agent_name(p)).collect::<Vec<_>>();
        assert_eq!(
            names(&groups.first_class),
            ["Claude", "Codex", "Antigravity"]
        );
        assert!(groups.found.is_empty());
        assert_eq!(names(&groups.available), ["fx", "Pi", "Replay (dev)"]);
        assert_eq!(groups.ready_count, 0);
        assert_eq!(agent_state(&providers[3], &Value::Null), AgentState::Ready);
    }
}
