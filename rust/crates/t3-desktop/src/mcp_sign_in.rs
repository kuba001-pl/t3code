//! Signing an MCP server in from the notice that asks for it (`McpSignInCard.tsx`,
//! `McpSignInAction.tsx`, `McpSignInDialog.tsx`): the user approves in the browser and pastes
//! the address it lands on, which is often a page of the machine the agent runs on.

use std::collections::HashMap;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::t3_protocol::thread::TurnItem;

use crate::dialog::{self, Dismissed};
use crate::i18n::{meaning, t};
use crate::pictures::{self, Source};
use crate::prefs::dp;
use crate::session::{CallFailure, Machine, Selection, Session};
use crate::settings::widgets::{field, focus_ring};
use crate::theme::Theme;
use crate::time;
use crate::toast::{self, Kind, Toast};
use crate::ui::{Tipped as _, icon, link, theme};

/// `maxLength` of the address.
const MOST: usize = 16_384;

/// A notice that a server needs a sign-in.
#[derive(Clone, PartialEq)]
pub struct Notice {
    server: String,
    provider_thread: String,
    /// The agent just added the server, so the notice is a card.
    requested: bool,
    at: i64,
}

impl Notice {
    pub fn of(item: &TurnItem) -> Option<Self> {
        let asks = crate::work_log::fields(item).get("mcpSignIn")?;
        let base = &item.base;
        Some(Self {
            server: asks["server"].as_str()?.to_owned(),
            provider_thread: base.provider_thread_id.clone()?,
            requested: asks["requested"] == true,
            at: time::parse_iso_ms(base.started_at.as_ref().unwrap_or(&base.updated_at))
                .unwrap_or(0),
        })
    }
}

/// The dialog is wanted for a notice of the open thread.
pub struct RequestSignIn(Notice);

impl EventEmitter<RequestSignIn> for Session {}

/// What this app knows of sign-ins, until it is closed.
#[derive(Default)]
pub struct Held {
    /// When the server of a machine said it was signed in, by thread and name.
    signed_in: HashMap<(ServerKey, ThreadId, String), i64>,
    /// `mcpGateway.servers` of each machine, once a card asked for them.
    gateways: HashMap<ServerKey, Value>,
}

impl Session {
    fn signed_in(&self, notice: &Notice) -> bool {
        let Some(thread) = open_thread(self) else {
            return false;
        };
        let key = (self.key, thread, notice.server.clone());
        let at = self.sign_ins.signed_in.get(&key);
        at.is_some_and(|at| notice.at <= *at)
    }

    /// The gateway's entry of a server; asked for once.
    fn gateway_server(&mut self, name: &str, cx: &mut Context<Self>) -> (bool, Option<Value>) {
        let server = self.key;
        let Some(gateway) = self.sign_ins.gateways.get(&server) else {
            self.sign_ins.gateways.insert(server, Value::Null);
            let done =
                move |this: &mut Self, result: Result<Value, String>, cx: &mut Context<Self>| {
                    if let Ok(gateway) = result {
                        this.sign_ins.gateways.insert(server, gateway);
                        let thread = this.thread.clone();
                        thread.update(cx, |_, cx| cx.notify());
                    }
                };
            self.rpc_on(server, "mcpGateway.servers", json!({}), cx, done);
            return (false, None);
        };
        let mut listed = gateway["servers"].as_array().into_iter().flatten();
        let listed = listed.find(|entry| entry["name"] == name).cloned();
        (gateway["enabled"] == true, listed)
    }
}

fn open_thread(session: &Session) -> Option<ThreadId> {
    match &session.selection {
        Selection::Thread(thread) => Some(thread.clone()),
        _ => None,
    }
}

/// `isT3McpServer`: T3 itself hands the server to agents.
fn is_shared(settings: &Value, server: &str) -> bool {
    let own = settings["mcpServers"].as_object();
    let projects = settings["projectSettingsOverrides"].as_object();
    own.is_some_and(|servers| servers.contains_key(server))
        || projects
            .into_iter()
            .flat_map(|projects| projects.values())
            .any(|project| !project["mcpServers"][server]["transport"].is_null())
}

fn listed(settings: &Value, list: &str, server: &str) -> bool {
    let names = settings[list].as_array();
    names.is_some_and(|names| names.iter().any(|name| name == server))
}

/// The settings patch that adds `server` to one of its lists of names.
fn adding(settings: &Value, list: &str, server: &str) -> Value {
    let mut names = settings[list].as_array().cloned().unwrap_or_default();
    names.push(json!(server));
    json!({"patch": {list: names}})
}

/// What a notice's row offers after its label.
pub fn actions(
    notice: &Notice,
    id: &SharedString,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> Vec<AnyElement> {
    let read = session.read(cx);
    let machine: &Machine = read;
    if !machine.may("providers:manage") {
        return Vec::new();
    }
    let settings = &machine.server_settings;
    let server = notice.server.as_str();
    let shared = is_shared(settings, server);
    let says = |text: &'static str, ink| {
        let label = div().flex_none().text_sm().text_color(ink).child(text);
        vec![label.into_any_element()]
    };
    if read.signed_in(notice) {
        return says(t("Signed in"), theme.success_foreground);
    }
    if !shared && listed(settings, "disabledAgentMcpServers", server) {
        let label = meaning(0xf43f_a890_850a_3e27, "Turned off");
        return says(label, theme.muted_foreground);
    }
    let button = |name: &str, label: &str| link(format!("{id}/{name}"), label, false, theme);
    let (opens, asked) = (session.clone(), notice.clone());
    let sign_in = button("sign-in", t("Sign in"))
        .tip(tr!("Sign in to {server}", server))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            opens.update(cx, |_, cx| cx.emit(RequestSignIn(asked.clone())));
        });
    let mut actions = vec![sign_in.into_any_element()];
    if !machine.may("settings:write") || !settings.is_object() {
        return actions;
    }
    let write = |patch: Value| {
        let session = session.clone();
        move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
            cx.stop_propagation();
            let patch = patch.clone();
            session.update(cx, |session, cx| {
                session.rpc("server.updateSettings", patch, cx, |_, result, cx| {
                    if let Err(error) = result {
                        toast::show(Toast::new(Kind::Error, error), cx);
                    }
                });
            });
        }
    };
    // Codex splits the keys of its settings at every dot, so such a name cannot be turned off.
    if !shared && !server.contains('.') {
        let off = button("off", t("Turn off"))
            .tip(tr!("Turn off {server} for agents in T3 Code", server))
            .on_click(write(adding(settings, "disabledAgentMcpServers", server)));
        actions.push(off.into_any_element());
    } else if settings["dismissedMcpSignIns"].is_array()
        && !listed(settings, "dismissedMcpSignIns", server)
    {
        let hush = button("hush", t("Don't ask again"))
            .tip(tr!("Don't ask to sign in to {server} again", server))
            .on_click(write(adding(settings, "dismissedMcpSignIns", server)));
        actions.push(hush.into_any_element());
    }
    actions
}

/// The card for a server the agent just added, or `None` for a notice that stays a row.
pub fn card(
    item: &TurnItem,
    session: &Entity<Session>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let notice = Notice::of(item).filter(|notice| notice.requested)?;
    let (gateway, listed) =
        session.update(cx, |session, cx| session.gateway_server(&notice.server, cx));
    let read = session.read(cx);
    let held = gateway
        && listed
            .as_ref()
            .is_some_and(|entry| entry["signIn"] == "signed-in");
    let signed_in = held || read.signed_in(&notice);
    let allowed = read.may("providers:manage");
    let logo = listed
        .as_ref()
        .and_then(|entry| Source::address(entry["icon"].as_str()?));
    let mut mark = |size: Pixels| {
        logo.as_ref()
            .and_then(|logo| pictures::small(logo, size, theme, window, cx))
            .unwrap_or_else(|| icon("globe", size, theme.muted_foreground).into_any_element())
    };
    let server = notice.server.clone();
    if signed_in || !allowed {
        let label = if signed_in {
            tr!("Signed in to {server}", server)
        } else {
            tr!("{server} needs a sign-in in T3 Code", server)
        };
        let row = div()
            .flex()
            .items_center()
            .min_h(dp(24.))
            .gap(dp(6.))
            .px(dp(2.))
            .text_sm()
            .line_height(dp(22.75))
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(dp(24.))
                    .child(mark(dp(16.))),
            )
            .child(div().min_w_0().truncate().child(label))
            .when(signed_in, |row| {
                row.child(icon("check", dp(14.), theme.success_foreground))
            });
        return Some(row.into_any_element());
    }
    let summary = listed
        .as_ref()
        .and_then(|entry| entry["summary"].as_str())
        .filter(|summary| !summary.is_empty())
        .map(str::to_owned);
    let mark = mark(dp(20.));
    let opens = session.clone();
    let id = SharedString::from(format!("sign-in-{}", item.base.id));
    let (fill, over) = (theme.primary, theme.primary_hover);
    let button = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .h(dp(24.))
        .px_2()
        .rounded(crate::theme::radius())
        .bg(fill)
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.primary_foreground)
        .cursor_pointer()
        .tab_index(0)
        .hover(move |style| style.bg(over))
        .child(t("Sign in"))
        .on_click(move |_, _, cx| {
            let notice = notice.clone();
            opens.update(cx, |_, cx| cx.emit(RequestSignIn(notice)));
        });
    let edge = theme.border.opacity(0.6);
    Some(
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap_3()
            .rounded(crate::theme::radius_xl())
            .border_1()
            .border_color(edge)
            .bg(theme.card)
            .p_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(dp(36.))
                            .rounded(crate::theme::radius())
                            .border_1()
                            .border_color(edge)
                            .bg(theme.background)
                            .child(mark),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(dp(2.))
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(tr!("Sign in to {server}", server)),
                            )
                            .children(summary.map(|summary| {
                                div()
                                    .truncate()
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .text_color(theme.muted_foreground)
                                    .child(summary)
                            })),
                    )
                    .child(button),
            )
            .child(
                div()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.muted_foreground)
                    .child(t(
                        "The agent needs this sign-in to use the server. You'll finish it in your browser.",
                    )),
            )
            .into_any_element(),
    )
}

enum Step {
    Starting,
    Ready(String),
    Finishing(String),
    Failed(Option<String>, String),
}

impl Step {
    fn url(&self) -> Option<&str> {
        match self {
            Self::Starting => None,
            Self::Ready(url) | Self::Finishing(url) => Some(url),
            Self::Failed(url, _) => url.as_deref(),
        }
    }
}

type Done = Box<dyn Fn(&mut App)>;

/// Whose sign-in it is.
enum Target {
    /// The agent's own, for the thread that asked.
    Agent {
        thread: Option<ThreadId>,
        provider_thread: String,
    },
    /// The one a machine's MCP gateway holds for every agent.
    Gateway { machine: ServerKey, done: Done },
}

/// `useMcpSignInDialog`.
pub struct SignInDialog {
    session: Entity<Session>,
    server: String,
    target: Target,
    step: Step,
    address: Entity<InputState>,
    copied: bool,
    /// Open page, Copy link, Cancel and the primary button.
    stops: [FocusHandle; 4],
    _events: Subscription,
}

impl EventEmitter<Dismissed> for SignInDialog {}

impl SignInDialog {
    pub fn new(
        session: Entity<Session>,
        RequestSignIn(notice): &RequestSignIn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let target = Target::Agent {
            thread: open_thread(session.read(cx)),
            provider_thread: notice.provider_thread.clone(),
        };
        Self::open(session, notice.server.clone(), target, window, cx)
    }

    /// The sign-in of the Tools settings; `done` hears that the server took it.
    pub fn of_gateway(
        session: Entity<Session>,
        (machine, server): (ServerKey, String),
        done: impl Fn(&mut App) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let done = Box::new(done);
        Self::open(
            session,
            server,
            Target::Gateway { machine, done },
            window,
            cx,
        )
    }

    fn open(
        session: Entity<Session>,
        server: String,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let address = cx
            .new(|cx| InputState::new(window, cx).validate(|text, _| text.chars().count() <= MOST));
        let events = cx.subscribe(&address, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => this.finish(cx),
            _ => {}
        });
        let stops = std::array::from_fn(|_| cx.focus_handle());
        let mut dialog = Self {
            session,
            server,
            target,
            step: Step::Starting,
            address,
            copied: false,
            stops,
            _events: events,
        };
        window.focus(&dialog.stops[2], cx);
        dialog.begin(cx);
        dialog
    }

    fn input(&self) -> Value {
        match &self.target {
            Target::Agent {
                thread,
                provider_thread,
            } => json!({
                "threadId": thread,
                "providerThreadId": provider_thread,
                "server": self.server,
            }),
            Target::Gateway { .. } => json!({"server": self.server}),
        }
    }

    fn call(&mut self, method: &'static str, input: Value, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let machine = match &self.target {
            Target::Agent { .. } => session.current,
            Target::Gateway { machine, .. } => *machine,
        };
        let answer = session.call_on(machine, method, input);
        cx.spawn(async move |this, cx| {
            let result = answer.await;
            let _ = this.update(cx, |this, cx| this.answered(result, cx));
        })
        .detach();
    }

    fn answered(&mut self, result: Result<Value, CallFailure>, cx: &mut Context<Self>) {
        match result {
            Ok(answer) => match answer["authorizationUrl"].as_str() {
                Some(url) => self.step = Step::Ready(url.to_owned()),
                None => self.done(&answer, cx),
            },
            Err(failure) => {
                let url = self.step.url().map(str::to_owned);
                self.step = Step::Failed(url, failure.message);
            }
        }
        cx.notify();
    }

    fn begin(&mut self, cx: &mut Context<Self>) {
        self.step = Step::Starting;
        let method = match self.target {
            Target::Agent { .. } => "provider.mcpSignIn.start",
            Target::Gateway { .. } => "mcpGateway.signIn.start",
        };
        self.call(method, self.input(), cx);
        cx.notify();
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        let typed = self.address.read(cx).value().trim().to_owned();
        let Some(url) = self.step.url().map(str::to_owned) else {
            return;
        };
        if typed.is_empty() || matches!(self.step, Step::Finishing(_)) {
            return;
        }
        self.step = Step::Finishing(url);
        let mut input = self.input();
        input["callbackUrl"] = json!(typed);
        let method = match self.target {
            Target::Agent { .. } => "provider.mcpSignIn.complete",
            Target::Gateway { .. } => "mcpGateway.signIn.complete",
        };
        self.call(method, input, cx);
        cx.notify();
    }

    fn done(&self, answer: &Value, cx: &mut Context<Self>) {
        let at = answer["signedInAt"].as_str().and_then(time::parse_iso_ms);
        let server = self.server.clone();
        let (machine, thread) = match &self.target {
            Target::Agent { thread, .. } => (None, thread.clone()),
            Target::Gateway { machine, .. } => (Some(*machine), None),
        };
        self.session.update(cx, |session, cx| {
            let machine = machine.unwrap_or(session.key);
            if let (Some(at), Some(thread)) = (at, thread) {
                let held = session.sign_ins.signed_in.entry((machine, thread, server));
                let held = held.or_insert(at);
                *held = at.max(*held);
            }
            session.sign_ins.gateways.remove(&machine);
            session.thread.clone().update(cx, |_, cx| cx.notify());
        });
        if let Target::Gateway { done, .. } = &self.target {
            done(cx);
        }
        let title = tr!("Signed in to {server}", server = self.server.clone());
        toast::show(Toast::new(Kind::Success, title), cx);
        cx.emit(Dismissed);
    }
}

impl Render for SignInDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let [open, copy, cancel, submit] = &self.stops;
        let url = self.step.url().map(str::to_owned);
        let address = gpui_kit::Focusable::focus_handle(self.address.read(cx), cx);
        let finishing = matches!(self.step, Step::Finishing(_));
        let form = url.clone().map(|url| {
            let (page, link) = (url.clone(), url);
            let glyph = if self.copied { "check" } else { "copy" };
            let open = dialog::outline_button(true, "sign-in-open", "", open, &theme)
                .gap(dp(6.))
                .child(
                    icon("external-link", dp(14.), theme.foreground)
                        .mx(dp(crate::settings::widgets::ICON_INSET)),
                )
                .child(t("Open sign-in page"))
                .on_click(move |_, _, cx| cx.open_url(&page));
            let copy = dialog::focusable(
                crate::settings::widgets::ghost_button(
                    "sign-in-copy",
                    Some(glyph),
                    Some(t("Copy link").into()),
                    28.,
                    &theme,
                )
                .text_sm(),
                copy,
                &theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(link.clone()));
                this.copied = true;
                cx.notify();
            }));
            let input = field(&theme, None)
                .h(dp(32.))
                .px(dp(11.))
                .w_full()
                .when(address.is_focused(window), |frame| {
                    focus_ring(frame, &theme)
                })
                .when(finishing, |frame| frame.opacity(0.64))
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&self.address)
                            .appearance(false)
                            .disabled(finishing)
                            .px_0()
                            .h(dp(30.)),
                    ),
                );
            div()
                .flex()
                .flex_col()
                .gap_4()
                .child(div().flex().flex_wrap().gap_2().child(open).child(copy))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(dp(6.))
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.foreground)
                        .child(t("Address of the page your browser opened"))
                        .child(input),
                )
        });
        let starting = matches!(self.step, Step::Starting).then(|| {
            div()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(t("Starting the sign-in…"))
        });
        let failure = match &self.step {
            Step::Failed(_, message) => Some(
                div()
                    .mt_3()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.destructive)
                    .child(message.clone()),
            ),
            _ => None,
        };
        let body = div().children(starting).children(form).children(failure);
        let retries = url.is_none() && matches!(self.step, Step::Failed(..));
        let blank = self.address.read(cx).value().trim().is_empty();
        let off = !retries && (url.is_none() || finishing || blank);
        let label = if retries {
            t("Try again")
        } else {
            t("Finish sign-in")
        };
        let footer = dialog::bare_footer()
            .child(
                dialog::cancel_button(false, cancel, &theme)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Dismissed))),
            )
            .child(
                dialog::submit_button(false, label, off, submit, &theme).on_click(cx.listener(
                    move |this, _, _, cx| {
                        if retries {
                            this.begin(cx);
                        } else {
                            this.finish(cx);
                        }
                    },
                )),
            );
        let mut stops = Vec::new();
        if url.is_some() {
            stops.extend([self.stops[0].clone(), self.stops[1].clone()]);
            stops.push(address);
        }
        stops.push(self.stops[2].clone());
        if !off {
            stops.push(self.stops[3].clone());
        }
        let close = cx.weak_entity();
        dialog::Frame {
            id: "mcp-sign-in-dialog",
            width: 512.,
            title: tr!("Sign in to {server}", server = self.server.clone()).into(),
            description: Some(
                t("Approve access in your browser. It then opens a page that may not load: copy that page's address and paste it here.")
                    .into(),
            ),
            stops,
            bare_footer: true,
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = close.update(cx, |_, cx| cx.emit(Dismissed));
        })
    }
}
