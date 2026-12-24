//! `LinkedEnvironmentsSettings`: the links a machine holds to others, and the two dialogs that
//! make them. A pairing code this app creates goes from the machine that made it straight into
//! the link request; it is never kept, shown or logged.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AsyncApp, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::errors::RpcError;
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{ConnectionStatus, FailureReason};

use super::fleet::{Graph, NodeKind, Offer, OfferPath, Outgoing};
use super::pairing_link::checkbox;
use super::{Choice, SelectSize, dialogs, wizard};
use crate::environments::is_loopback;
use crate::i18n::t;
use crate::peer_links::{Access, Health, PeerLink};
use crate::prefs::dp;
use crate::session::Session;
use crate::session::grants::Grants;
use crate::session::machine::Machine;
use crate::settings::SettingsView;
use crate::settings::widgets::{self, Row};
use crate::theme::Theme;
use crate::toast::{Kind, Toast, show as toast};
use crate::ui::{Tipped, icon};

const ADDRESS: &str = "dialog-link-address";
const CODE: &str = "dialog-link-code";

/// A machine's links as last listed. Listing asks every linked machine whether it answers, so
/// they are read when the page shows, not on a timer.
pub struct Links {
    state: Outgoing,
    at: Instant,
    waiting: bool,
}

#[derive(Default)]
pub struct State {
    lists: HashMap<ServerKey, Links>,
    /// Links being forgotten: the machine holding each, and the one it goes to.
    forgetting: HashSet<(ServerKey, String)>,
    dialog: Option<Dialog>,
}

impl State {
    /// Whether a link is being made, which its dialog stays open for.
    pub fn is_busy(&self) -> bool {
        self.dialog.as_ref().is_some_and(|dialog| dialog.busy)
    }

    pub fn close(&mut self) {
        self.dialog = None;
    }
}

pub(super) fn id_of(machine: &Machine) -> String {
    let id = machine.environment_id().map(str::to_owned);
    id.unwrap_or_else(|| format!("machine-{}", machine.key))
}

pub(super) fn manages_access(machine: &Machine) -> bool {
    machine.is_connected() && machine.may("access:write")
}

fn is_host(machine: &Machine) -> bool {
    machine.is_connected() && machine.offers_linked_environments() && machine.may("access:read")
}

pub(super) fn outgoing(view: &SettingsView, machine: &Machine) -> Outgoing {
    if machine.is_connected() && !machine.offers_linked_environments() {
        return Outgoing::Off;
    }
    if !is_host(machine) {
        return Outgoing::Unknown;
    }
    let list = view.links.lists.get(&machine.key);
    list.map_or(Outgoing::Loading, |list| list.state.clone())
}

/// `LinkableMachine.urls`: where another machine can reach this one, most preferred first. A
/// loopback address names whichever machine opens it.
pub(super) fn reachable_urls(machine: &Machine) -> Vec<String> {
    let reported = machine.server_config["directEndpoints"].as_array();
    let reported = (reported.into_iter().flatten())
        .filter_map(|endpoint| endpoint["httpBaseUrl"].as_str().map(str::to_owned));
    let saved = machine.saved.routes.iter().map(|route| route.url.clone());
    let mut urls: Vec<String> = Vec::new();
    for url in reported.chain(saved) {
        let here = url::Url::parse(&url).is_ok_and(|url| is_loopback(&url));
        if !here && !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

/// Reads what the page shows of each machine once it can be asked, and forgets it once it cannot.
pub(super) fn follow(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let machines = &view.host.read(cx).machines;
    let keys: Vec<ServerKey> = machines.iter().map(|machine| machine.key).collect();
    view.links.lists.retain(|key, _| keys.contains(key));
    for key in keys {
        if !is_host(view.host.read(cx).machine(key)) {
            view.links.lists.remove(&key);
        } else if !view.links.lists.contains_key(&key) {
            list(view, key, cx);
        }
    }
}

/// `useLiveRefresh`: links made elsewhere are not pushed, so coming back to the window asks again.
pub fn window_shown(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    const FRESH: Duration = Duration::from_secs(10);
    let stale: Vec<ServerKey> = (view.links.lists.iter())
        .filter(|(_, list)| !list.waiting && list.at.elapsed() > FRESH)
        .map(|(key, _)| *key)
        .collect();
    for key in stale {
        list(view, key, cx);
    }
}

fn list(view: &mut SettingsView, key: ServerKey, cx: &mut Context<SettingsView>) {
    let entry = view.links.lists.entry(key).or_insert_with(|| Links {
        state: Outgoing::Loading,
        at: Instant::now(),
        waiting: true,
    });
    entry.waiting = true;
    let answer = (view.host.read(cx)).call_on(key, "peerLinks.list", json!({}));
    cx.spawn(async move |this, cx| {
        let state = match answer.await {
            Ok(mut value) => match serde_json::from_value(value["links"].take()) {
                Ok(links) => Outgoing::Loaded(links),
                Err(error) => Outgoing::Failed(error.to_string()),
            },
            Err(failure) => Outgoing::Failed(failure.message),
        };
        let _ = this.update(cx, |this, cx| {
            if let Some(list) = this.links.lists.get_mut(&key) {
                *list = Links {
                    state,
                    at: Instant::now(),
                    waiting: false,
                };
                cx.notify();
            }
        });
    })
    .detach();
}

/// `size="xs" variant="default"` with a plus: starts a link from one machine.
pub(super) fn link_button(id: impl Into<SharedString>, theme: &Theme) -> Stateful<Div> {
    wizard::primary_button(
        id,
        crate::i18n::meaning(0xa840_7ad2_baaf_4575, "Link"),
        false,
        theme,
    )
    .h(dp(24.))
    .px(dp(8.))
    .gap_1()
    .text_xs()
    .line_height(dp(16.))
    .flex_row_reverse()
    .child(icon("plus", dp(12.), theme.primary_foreground))
}

/// The links of every machine that offers them, one section each.
pub(super) fn sections(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let host = view.host.read(cx);
    let several = host.machines.len() > 2;
    let mut hosts: Vec<(ServerKey, String, Outgoing, bool)> = (host.machines.iter())
        .filter(|machine| is_host(machine))
        .map(|machine| {
            let label = machine.saved.label.clone();
            let outgoing = outgoing(view, machine);
            let writes = manages_access(machine);
            (machine.key, label, outgoing, writes)
        })
        .collect();
    let primary = host.primary().key;
    hosts.sort_by_key(|(key, ..)| *key != primary);
    let named = hosts.len() > 1;
    let mut sections = Vec::new();
    for (key, label, outgoing, writes) in hosts {
        let actions = writes.then(|| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .children(several.then(|| {
                    widgets::outline_button(
                        SharedString::from(format!("link-several-{key}")),
                        None,
                        crate::i18n::meaning(0x8e33_78b5_26d6_15f4, "Link several…"),
                        true,
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        open(this, Dialog::several(key, HashSet::new(), false, 0), cx);
                    }))
                }))
                .child(link_button(format!("link-from-{key}"), theme).on_click(
                    cx.listener(move |this, _, _, cx| open(this, Dialog::one(key, None), cx)),
                ))
                .into_any_element()
        });
        let message = |title: &'static str, description: Option<String>| {
            let row = Row::new(title);
            let row = match description {
                Some(description) => row.description(description),
                None => row,
            };
            vec![row.render(theme)]
        };
        let rows = match &outgoing {
            Outgoing::Failed(error) => message(
                t("Could not load linked environments"),
                Some(error.clone()),
            ),
            Outgoing::Loaded(links) if links.is_empty() => message(
                t("No linked environments"),
                Some(t("Link another machine running T3 Code, such as a VPS, so agents here can launch and drive threads there.").into()),
            ),
            Outgoing::Loaded(links) => {
                let now = crate::time::now_ms();
                (links.iter())
                    .map(|link| link_row(view, key, link, now, theme, cx))
                    .collect()
            }
            _ => message(t("Loading linked environments…"), None),
        };
        let title = match named {
            true => format!("{} · {label}", t("Linked environments")),
            false => t("Linked environments").into(),
        };
        let group = widgets::group(rows, theme);
        let id = SharedString::from(format!("links-{key}"));
        sections.push(widgets::section(id, title, actions, None, group, theme).into_any_element());
    }
    sections
}

/// `LinkedEnvironmentRow`.
fn link_row(
    view: &SettingsView,
    key: ServerKey,
    link: &PeerLink,
    now_ms: i64,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let health = link.health(now_ms);
    let status = health.text();
    let dot = match &health {
        Health::Reachable {
            expires_in_days: None,
        } => crate::device_setup::success(),
        Health::Reachable { .. } => theme.warning,
        Health::Expired | Health::Failing(_) => theme.destructive,
        Health::Unreachable(_) => theme.muted_foreground.opacity(0.3),
    };
    let muted = theme.muted_foreground;
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_4()
        .py_3()
        .child(
            div()
                .flex()
                .flex_1()
                .flex_col()
                .min_w_0()
                .gap_1()
                .text_xs()
                .line_height(dp(16.))
                .text_color(muted)
                .child(
                    div()
                        .flex()
                        .min_h(dp(20.))
                        .items_center()
                        .gap(dp(6.))
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "link-dot-{key}-{}",
                                    link.environment_id
                                )))
                                .size(dp(8.))
                                .flex_none()
                                .rounded_full()
                                .bg(dot)
                                .tip(status.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .line_height(dp(20.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(link.label.clone()),
                        ),
                )
                .child(format!("{} · {status}", link.access.about().0))
                .child(
                    div()
                        .truncate()
                        .text_color(widgets::fade(muted, 0.8))
                        .child(link.urls.join(", ")),
                ),
        )
        .children(forget_button(view, key, link, theme, cx))
        .into_any_element()
}

/// `useForgetPeerLink`, where this app's session may.
pub(super) fn forget_button(
    view: &SettingsView,
    key: ServerKey,
    link: &PeerLink,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<Stateful<Div>> {
    if !manages_access(view.host.read(cx).machine(key)) {
        return None;
    }
    let target = (key, link.environment_id.clone());
    let busy = view.links.forgetting.contains(&target);
    let label = link.label.clone();
    let id = SharedString::from(format!("forget-{key}-{}", link.environment_id));
    let text = if busy {
        t("Forgetting…")
    } else {
        t("Forget")
    };
    Some(
        widgets::outline_button(id, None, text, true, theme)
            .text_color(theme.error_foreground)
            .when(busy, |button| button.opacity(0.64))
            .when(!busy, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    let (target, name) = (target.clone(), label.clone());
                    let (title, text) = crate::i18n::question(&tr!("Forget {label}? Agents here stop working there, and their session on {label} ends too if it answers.", label));
                    this.confirm(
                        title,
                        text,
                        move |this, cx| forget(this, target.clone(), name.clone(), cx),
                        cx,
                    );
                }))
            }),
    )
}

fn forget(
    view: &mut SettingsView,
    target: (ServerKey, String),
    label: String,
    cx: &mut Context<SettingsView>,
) {
    let payload = json!({ "environmentId": target.1 });
    let answer = (view.host.read(cx)).call_on(target.0, "peerLinks.unlink", payload);
    view.links.forgetting.insert(target.clone());
    cx.notify();
    cx.spawn(async move |this, cx| {
        let result = answer.await;
        let _ = this.update(cx, |this, cx| {
            this.links.forgetting.remove(&target);
            match result {
                Err(failure) => toast(
                    Toast::new(Kind::Error, t("Could not forget the link"))
                        .description(failure.message),
                    cx,
                ),
                Ok(done) => {
                    let removed = done["removed"].as_bool() == Some(true);
                    if removed && done["endedThere"].as_bool() != Some(true) {
                        toast(
                            Toast::new(Kind::Warning, tr!("{label} did not answer", label))
                                .description(tr!("Revoke \"T3 Code · …\" in {label}'s Sharing & access to end the session there too.", label)),
                            cx,
                        );
                    }
                    list(this, target.0, cx);
                }
            }
            cx.notify();
        });
    })
    .detach();
}

/// Whether, and why not, the machine linked to can link back with no pasted code.
#[derive(Clone, Debug, PartialEq)]
enum Back {
    Offered,
    Blocked(String),
    Hidden,
}

/// `linkBackOffer`.
fn back_offer(view: &SettingsView, source: &Machine, target: Option<&Machine>) -> Back {
    let Some(target) = target.filter(|target| target.is_connected() && source.is_connected())
    else {
        return Back::Hidden;
    };
    let (from, to) = (&source.saved.label, &target.saved.label);
    let blocked = Back::Blocked;
    if !target.offers_linked_environments() {
        return blocked(tr!(
            "{target} cannot link back: Linked environments is off there.",
            target = to
        ));
    }
    if !manages_access(target) {
        return blocked(tr!(
            "{target} cannot link back: your session there cannot create links.",
            target = to
        ));
    }
    if !manages_access(source) {
        return blocked(tr!(
            "{target} cannot link back: your session on {source} cannot create pairing codes.",
            target = to,
            source = from
        ));
    }
    if reachable_urls(source).is_empty() {
        return blocked(tr!(
            "{target} cannot link back: this app has no address for {source} it can reach.",
            target = to,
            source = from
        ));
    }
    // Unknown or already there: offering it could replace a working token.
    let source = id_of(source);
    match outgoing(view, target) {
        Outgoing::Loaded(links) if !links.iter().any(|link| is_live(link, &source)) => {
            Back::Offered
        }
        _ => Back::Hidden,
    }
}

/// An expired link no longer counts as one.
fn is_live(link: &PeerLink, environment_id: &str) -> bool {
    link.environment_id == environment_id && link.status != crate::peer_links::Status::Expired
}

pub(super) fn back_offered(
    view: &SettingsView,
    graph: &Graph,
    from: usize,
    to: usize,
    cx: &gpui_kit::App,
) -> bool {
    let host = view.host.read(cx);
    let machine = |node: usize| host.machine_by_id(graph.environment_id(node));
    machine(from).is_some_and(|source| back_offer(view, source, machine(to)) == Back::Offered)
}

/// A machine a link can go to (`LinkableMachine`).
#[derive(Clone)]
struct Target {
    environment_id: String,
    label: String,
    icon: &'static str,
    /// Unset for one known only through another machine's link.
    key: Option<ServerKey>,
    connected: bool,
    linked: bool,
    urls: Vec<String>,
    /// The machine that links there at full access, so it can get a pairing code.
    via: Option<ServerKey>,
}

/// `useLinkableMachines`, then the machines only other links lead to.
fn targets(view: &SettingsView, source: ServerKey, cx: &gpui_kit::App) -> Vec<Target> {
    let host = view.host.read(cx);
    let own = match outgoing(view, host.machine(source)) {
        Outgoing::Loaded(links) => links,
        _ => Vec::new(),
    };
    let mut targets: Vec<Target> = (host.machines.iter())
        .filter(|machine| machine.key != source)
        .map(|machine| {
            let environment_id = id_of(machine);
            Target {
                label: machine.saved.label.clone(),
                icon: machine.icon(),
                key: Some(machine.key),
                connected: machine.is_connected(),
                linked: own.iter().any(|link| is_live(link, &environment_id)),
                urls: reachable_urls(machine),
                via: None,
                environment_id,
            }
        })
        .collect();
    let now = crate::time::now_ms();
    let source_id = id_of(host.machine(source));
    let hosts =
        (host.machines.iter()).filter(|machine| machine.key != source && manages_access(machine));
    for via in hosts {
        let Outgoing::Loaded(links) = outgoing(view, via) else {
            continue;
        };
        for link in links {
            let usable = link.environment_id != source_id
                && link.access == Access::Full
                && matches!(link.health(now), Health::Reachable { .. });
            if !usable {
                continue;
            }
            match (targets.iter_mut()).find(|target| target.environment_id == link.environment_id) {
                Some(target) => target.via = target.via.or(Some(via.key)),
                None => targets.push(Target {
                    environment_id: link.environment_id,
                    label: link.label,
                    icon: "server",
                    key: None,
                    connected: false,
                    linked: false,
                    urls: link.urls,
                    via: Some(via.key),
                }),
            }
        }
    }
    targets
}

#[derive(Clone, PartialEq)]
enum Pick {
    Nothing,
    Machine(String),
    Address,
}

/// What the map knows of a machine it opened the dialog for at an address.
#[derive(Clone)]
struct Known {
    urls: Vec<String>,
    /// The addresses are the linking machine's own saved ones.
    saved: bool,
    expected: Option<(String, String)>,
    /// The machine to ask for a code, and the one it links to.
    through: Option<(ServerKey, String, String)>,
}

#[derive(Clone)]
struct One {
    pick: Pick,
    known: Option<Known>,
    /// The target the user chose to paste a code for while this app could not create one.
    pasting: Option<String>,
    /// Targets whose machine, or the one linking to it, already failed to give a code.
    mint_failed: HashSet<String>,
    via_failed: HashSet<String>,
}

#[derive(Clone)]
enum Outcome {
    Linking,
    Linked { back: Option<Result<(), Failed>> },
    Failed(Failed),
}

#[derive(Clone)]
struct Several {
    picked: HashSet<ServerKey>,
    /// Lists only the machines the map picked.
    only: Option<HashSet<ServerKey>>,
    /// Machines the map picked that this app has no session on.
    unlisted: usize,
    outcomes: HashMap<ServerKey, Outcome>,
}

#[derive(Clone)]
enum Form {
    One(One),
    Several(Several),
}

#[derive(Clone)]
struct Dialog {
    source: ServerKey,
    access: Access,
    back: bool,
    busy: bool,
    form: Form,
}

impl Dialog {
    fn new(source: ServerKey, form: Form) -> Self {
        Self {
            source,
            access: Access::ApprovalRequired,
            back: false,
            busy: false,
            form,
        }
    }

    fn one(source: ServerKey, known: Option<(Pick, Option<Known>)>) -> Self {
        let (pick, known) = known.unwrap_or((Pick::Nothing, None));
        Self::new(
            source,
            Form::One(One {
                pick,
                known,
                pasting: None,
                mint_failed: HashSet::new(),
                via_failed: HashSet::new(),
            }),
        )
    }

    fn several(source: ServerKey, picked: HashSet<ServerKey>, only: bool, unlisted: usize) -> Self {
        Self::new(
            source,
            Form::Several(Several {
                only: only.then(|| picked.clone()),
                picked,
                unlisted,
                outcomes: HashMap::new(),
            }),
        )
    }
}

fn open(view: &mut SettingsView, dialog: Dialog, cx: &mut Context<SettingsView>) {
    wizard::close(view, cx);
    let address = match &dialog.form {
        Form::One(One {
            known: Some(known), ..
        }) => known.urls.first().cloned(),
        _ => None,
    };
    if let Some(address) = address {
        dialogs::put(view, ADDRESS, address);
    }
    view.links.dialog = Some(dialog);
    wizard::open(view, "link-environments", cx);
}

/// Opens the single link flow for what the map offers from one node to another.
pub(super) fn open_link(
    view: &mut SettingsView,
    graph: &Graph,
    from: usize,
    to: Option<usize>,
    cx: &mut Context<SettingsView>,
) {
    let host = view.host.read(cx);
    let key_of =
        |node: usize| (host.machine_by_id(graph.environment_id(node))).map(|machine| machine.key);
    let Some(source) = key_of(from) else {
        return;
    };
    let prefill = to.and_then(|to| {
        let offer = graph.offer(from, to)?;
        let id = graph.environment_id(to).to_owned();
        let NodeKind::Target { address } = &graph.nodes[to].kind else {
            return Some((Pick::Machine(id), None));
        };
        let own = match outgoing(view, host.machine(source)) {
            Outgoing::Loaded(links) => links.into_iter().find(|link| link.environment_id == id),
            _ => None,
        };
        let known = matches!(outgoing(view, host.machine(source)), Outgoing::Loaded(_));
        let label = graph.nodes[to].label.clone();
        let saved = own.is_some();
        let urls = own.map_or_else(|| address.iter().cloned().collect(), |link| link.urls);
        let through = match offer {
            Offer {
                path: OfferPath::Through(via),
                ..
            } => key_of(via).map(|via| (via, id.clone(), label.clone())),
            _ => None,
        };
        let expected = known.then_some((id, label));
        Some((
            Pick::Address,
            Some(Known {
                urls,
                saved,
                expected,
                through,
            }),
        ))
    });
    open(view, Dialog::one(source, prefill), cx);
}

pub(super) fn open_several(
    view: &mut SettingsView,
    graph: &Graph,
    from: usize,
    machines: &[usize],
    only: bool,
    cx: &mut Context<SettingsView>,
) {
    let host = view.host.read(cx);
    let key_of =
        |node: &usize| (host.machine_by_id(graph.environment_id(*node))).map(|machine| machine.key);
    let Some(source) = key_of(&from) else {
        return;
    };
    let picked: HashSet<ServerKey> = machines.iter().filter_map(key_of).collect();
    let unlisted = machines.len() - picked.len();
    open(view, Dialog::several(source, picked, only, unlisted), cx);
}

/// How a link gets its pairing code (`linkPairing`).
#[derive(Clone, Debug, PartialEq)]
enum Pairing {
    /// This app creates it there.
    Mint,
    Checking,
    /// A saved machine this app is not connected to: what to say, and whether a retry helps.
    Away {
        title: String,
        detail: Option<String>,
        retry: Option<&'static str>,
    },
    Paste {
        denied: bool,
    },
}

fn pairing(machine: Option<&Machine>, needs_address: bool, form: &One) -> Pairing {
    let Some(machine) = machine else {
        return Pairing::Paste { denied: false };
    };
    let name = &machine.saved.label;
    let away = |title: String, detail: Option<&str>, retry| Pairing::Away {
        title,
        detail: detail.map(str::to_owned),
        retry,
    };
    if !machine.saved.enabled {
        return away(
            tr!("{target} is turned off in this app.", target = name),
            Some(t("Turn it on to link without a pairing code.")),
            Some(t("Turn on")),
        );
    }
    match &machine.status {
        ConnectionStatus::Connected { .. } => {}
        ConnectionStatus::Connecting => {
            return away(tr!("Connecting to {label}…", label = name), None, None);
        }
        ConnectionStatus::Blocked(error) if error.reason == FailureReason::ApprovalPending => {
            return away(
                tr!("{target} has not approved this device yet.", target = name),
                Some(&error.detail),
                None,
            );
        }
        ConnectionStatus::Blocked(error) => {
            return away(
                tr!("Could not connect to {target}.", target = name),
                Some(&error.detail),
                Some(t("Reconnect")),
            );
        }
        ConnectionStatus::Reconnecting { .. } | ConnectionStatus::Closed => {
            return away(
                tr!("{target} is not online in T3 Code.", target = name),
                Some(t(
                    "Start T3 Code there, then reconnect to link without a pairing code.",
                )),
                Some(t("Reconnect")),
            );
        }
    }
    if needs_address || form.mint_failed.contains(&id_of(machine)) {
        return Pairing::Paste { denied: false };
    }
    match &machine.grants {
        Grants::Known(_) if machine.may("access:write") => Pairing::Mint,
        Grants::Known(_) => Pairing::Paste { denied: true },
        _ => Pairing::Checking,
    }
}

/// What the single link form comes to with what is picked and typed now.
struct Resolved {
    targets: Vec<Target>,
    pick: Pick,
    target: Option<Target>,
    needs_address: bool,
    pairing: Pairing,
    /// The machine that gets the code, and the one it goes to.
    through: Option<(ServerKey, String, String)>,
    /// What the map knew, while its address is left as it was.
    known: Option<Known>,
    /// Tells one target from another, so a choice made for one never goes to the next.
    about: String,
    back: Back,
    ready: bool,
}

fn resolve(view: &SettingsView, dialog: &Dialog, form: &One, cx: &gpui_kit::App) -> Resolved {
    let host = view.host.read(cx);
    let targets = targets(view, dialog.source, cx);
    let address = dialogs::text(view, ADDRESS).trim().to_owned();
    let pick = match &form.pick {
        Pick::Nothing if targets.is_empty() => Pick::Address,
        pick => pick.clone(),
    };
    let target = match &pick {
        Pick::Machine(id) => targets.iter().find(|target| target.environment_id == *id),
        _ => None,
    };
    let target = target.cloned();
    let known = (form.known.clone()).filter(|known| {
        pick == Pick::Address && known.urls.first().is_some_and(|url| *url == address)
    });
    let needs_address =
        pick != Pick::Nothing && target.as_ref().is_none_or(|target| target.urls.is_empty());
    let picked = match &pick {
        Pick::Machine(id) => id.as_str(),
        Pick::Address => "address",
        Pick::Nothing => "",
    };
    let about = if needs_address {
        format!("{picked}\n{address}")
    } else {
        picked.to_owned()
    };
    let code = !dialogs::text(view, CODE).trim().is_empty();
    let machine = (target.as_ref())
        .and_then(|target| target.key)
        .map(|key| host.machine(key));
    let automatic = pairing(machine, needs_address, form);
    let pasting = code || form.pasting.as_ref() == Some(&about);
    let pairing = match automatic {
        Pairing::Mint if !code => Pairing::Mint,
        Pairing::Paste { denied } => Pairing::Paste { denied },
        _ if pasting => Pairing::Paste { denied: false },
        waiting => waiting,
    };
    let through = if code {
        None
    } else {
        let known = known.as_ref().and_then(|known| known.through.clone());
        let routed = (target.as_ref())
            .filter(|_| pairing != Pairing::Mint)
            .and_then(|target| {
                Some((
                    target.via?,
                    target.environment_id.clone(),
                    target.label.clone(),
                ))
            });
        known.or(routed)
    };
    let through = through.filter(|(via, id, _)| {
        let via = host.machine(*via);
        // The machine holding the link refuses a level this app's session there does not hold.
        let allowed = match dialog.access {
            Access::Full => via.may("settings:write") && via.may("source-control:write"),
            _ => true,
        };
        manages_access(via) && allowed && !form.via_failed.contains(id)
    });
    let back = back_offer(view, host.machine(dialog.source), machine);
    let ready = through.is_some()
        || (pick != Pick::Nothing
            && (!needs_address || !address.is_empty())
            && (pairing == Pairing::Mint || code));
    Resolved {
        targets,
        pick,
        target,
        needs_address,
        pairing,
        through,
        known,
        about,
        back,
        ready,
    }
}

fn change(
    view: &mut SettingsView,
    cx: &mut Context<SettingsView>,
    change: impl FnOnce(&mut Dialog),
) {
    if let Some(dialog) = view.links.dialog.as_mut().filter(|dialog| !dialog.busy) {
        change(dialog);
        cx.notify();
    }
}

fn change_one(view: &mut SettingsView, cx: &mut Context<SettingsView>, act: impl FnOnce(&mut One)) {
    change(view, cx, |dialog| {
        if let Form::One(form) = &mut dialog.form {
            act(form);
        }
    });
}

pub(super) fn dialog(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let dialog = view.links.dialog.clone()?;
    Some(match &dialog.form {
        Form::One(form) => one_dialog(view, &dialog, form, theme, window, cx),
        Form::Several(form) => several_dialog(view, &dialog, form, theme, cx),
    })
}

fn label(text: &'static str, theme: &Theme) -> Div {
    div()
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(text)
}

fn hint(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(text.into())
}

fn stack() -> Div {
    div().flex().flex_col().gap(dp(6.))
}

/// `LinkAccessPicker`.
fn access_picker(
    view: &SettingsView,
    dialog: &Dialog,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Div {
    let choices = (Access::ALL.into_iter())
        .map(|access| {
            let (label, description, icon) = access.about();
            Choice {
                icon: Some(icon),
                description: Some(description.into()),
                ..Choice::new(access.value(), label)
            }
        })
        .collect();
    let current = Value::from(dialog.access.value());
    let select = view.select_as(
        "dialog-link-access",
        &current,
        choices,
        398.,
        SelectSize::Default,
        theme,
        cx,
        |this, value, cx| {
            let picked = value.as_str().and_then(Access::from_value);
            change(this, cx, |dialog| {
                dialog.access = picked.unwrap_or(dialog.access);
            });
        },
    );
    let about = format!(
        "{} {}",
        dialog.access.about().1,
        t(
            "An agent never gets more access there than its own mode here. Below full access, it can change only threads this link started, not that machine's own threads, projects or settings."
        )
    );
    stack()
        .child(label(t("What agents here may do there"), theme))
        .child(select)
        .child(hint(about, theme))
}

/// The opt-in to also link the other way.
fn back_row(
    dialog: &Dialog,
    title: String,
    description: String,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Stateful<Div> {
    let busy = dialog.busy;
    div()
        .id("dialog-link-back")
        .flex()
        .items_start()
        .gap(dp(10.))
        .when(!busy, |row| {
            row.cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                change(this, cx, |dialog| dialog.back = !dialog.back);
            }))
        })
        .child(div().mt(dp(2.)).child(checkbox(dialog.back, busy, theme)))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(dp(2.))
                .min_w_0()
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(title),
                )
                .child(hint(description, theme)),
        )
}

/// `Alert`: a line in a box, amber when it needs the user.
fn alert(
    title: String,
    detail: Option<String>,
    warning: bool,
    action: Option<AnyElement>,
    theme: &Theme,
) -> Div {
    let (line, fill) = if warning {
        let tint = if theme.is_dark() { 0.16 } else { 0.08 };
        (theme.warning.opacity(0.32), theme.warning.opacity(tint))
    } else {
        (theme.border, widgets::fade(theme.input, 0.32))
    };
    div()
        .flex()
        .items_start()
        .gap_2()
        .px(dp(14.))
        .py_3()
        .rounded(crate::theme::radius_xl())
        .border_1()
        .border_color(line)
        .bg(fill)
        .text_sm()
        .line_height(dp(20.))
        .children(warning.then(|| {
            div()
                .mt(dp(2.))
                .flex_none()
                .child(icon("triangle-alert", dp(16.), theme.warning))
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(title),
                )
                .children(
                    detail.map(|detail| div().text_color(theme.muted_foreground).child(detail)),
                ),
        )
        .children(action)
}

const ANOTHER: &str = "another-address";

/// `LinkMachineSelect`.
fn machine_select(
    view: &SettingsView,
    resolved: &Resolved,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Div {
    let choices = resolved.targets.iter().map(|target| {
        let state = if target.linked {
            Some(crate::i18n::meaning(0x8461_2fad_bee5_4841, "Linked"))
        } else {
            (!target.connected).then_some(t("Not connected"))
        };
        let label = match state {
            Some(state) => format!("{} · {state}", target.label),
            None => target.label.clone(),
        };
        Choice {
            icon: Some(target.icon),
            selected_label: Some(target.label.clone().into()),
            ..Choice::new(target.environment_id.clone(), label)
        }
    });
    let unpicked = (resolved.pick == Pick::Nothing).then(|| Choice {
        disabled: true,
        ..Choice::new("", t("Choose a machine"))
    });
    let choices = (unpicked.into_iter())
        .chain(choices)
        .chain([Choice::new(ANOTHER, t("Another address…"))])
        .collect();
    let current = match &resolved.pick {
        Pick::Machine(id) => id.as_str(),
        Pick::Address => ANOTHER,
        Pick::Nothing => "",
    };
    let select = view.select_as(
        "dialog-link-machine",
        &Value::from(current),
        choices,
        398.,
        SelectSize::Default,
        theme,
        cx,
        |this, value, cx| {
            let pick = match value.as_str() {
                Some(ANOTHER) => Pick::Address,
                Some(id) => Pick::Machine(id.to_owned()),
                None => return,
            };
            // What was typed or ticked belongs to the machine picked before.
            this.inputs.remove(CODE);
            this.scratch.remove(CODE);
            change(this, cx, |dialog| {
                dialog.back = false;
                if let Form::One(form) = &mut dialog.form {
                    form.pick = pick;
                }
            });
        },
    );
    // The web's select ends with a hidden input, which takes the stack's gap too.
    stack()
        .child(label(t("Machine"), theme))
        .child(select)
        .child(div())
}

fn one_dialog(
    view: &mut SettingsView,
    dialog: &Dialog,
    form: &One,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let resolved = resolve(view, dialog, form, cx);
    let host = view.host.read(cx);
    let source = host.machine(dialog.source).saved.label.clone();
    let via = (resolved.through.as_ref())
        .map(|(via, _, target)| (host.machine(*via).saved.label.clone(), target.clone()));
    let busy = dialog.busy;
    let title = match (&via, &resolved.target) {
        (Some((_, target)), _) => tr!("Link {source} to {target}", source, target),
        (None, Some(target)) => tr!("Link {source} to {target}", source, target = target.label),
        _ => tr!("Link {label} to another machine", label = source),
    };
    let mut fields: Vec<AnyElement> = Vec::new();
    let from_map = (resolved.known.as_ref()).is_some_and(|known| known.through.is_some());
    if !resolved.targets.is_empty() && !(via.is_some() && from_map) {
        fields.push(machine_select(view, &resolved, theme, cx).into_any_element());
    }
    if resolved.target.as_ref().is_some_and(|target| target.linked) {
        let text = t("Already linked. Linking again renews it with the access you pick.");
        fields.push(hint(text, theme).into_any_element());
    }
    if let Some((via, target)) = &via {
        let text = tr!(
            "{via} links to {target} at full access, so it gets the pairing code. No code to paste.",
            via,
            target
        );
        fields.push(hint(text, theme).into_any_element());
    }
    if resolved.needs_address && via.is_none() {
        let input = dialogs::input(
            view,
            ADDRESS,
            "https://box.example.ts.net",
            false,
            busy,
            theme,
            window,
            cx,
        );
        let note = resolved.target.as_ref().map(|target| {
            tr!("This app has no address for {} that another machine can reach. Enter its https or Tailscale address.", _ = target.label)
        });
        let field = stack()
            .child(label(t("Address"), theme))
            .child(input)
            .children(note.map(|note| hint(note, theme)));
        fields.push(field.into_any_element());
        let address = dialogs::text(view, ADDRESS);
        if !address.trim().is_empty() {
            let text = t(
                "This app cannot confirm it is one of your machines. The pairing code you paste is sent there.",
            );
            let detail = format!("{text}\n{}", destination(&address));
            fields.push(
                alert(
                    t("Check this address").into(),
                    Some(detail),
                    true,
                    None,
                    theme,
                )
                .into_any_element(),
            );
        }
    }
    let unpaired = resolved.pick != Pick::Nothing && via.is_none();
    match &resolved.pairing {
        Pairing::Paste { denied } if unpaired => {
            let machine = resolved.target.as_ref().map(|target| target.label.clone());
            let placeholder = if machine.is_none() {
                t("From Sharing & access there, or t3 pair")
            } else {
                t("Paste the code")
            };
            let input = dialogs::input(view, CODE, placeholder, false, busy, theme, window, cx);
            let field = stack()
                .child(label(t("Pairing code"), theme))
                .child(input)
                .children(machine.as_ref().filter(|_| *denied).map(|machine| {
                    let text = tr!("Your session on {} cannot create pairing codes.", _ = machine);
                    hint(text, theme)
                }))
                .children(machine.as_ref().map(|machine| {
                    let text = tr!("Create a link on {}: Settings → Sharing & access → Authorized clients → Create link, then paste its code here.", _ = machine);
                    hint(text, theme)
                }));
            fields.push(field.into_any_element());
        }
        waiting @ (Pairing::Checking | Pairing::Away { .. }) if unpaired => {
            fields.push(wait(&resolved, waiting, busy, theme, cx).into_any_element());
        }
        _ => {}
    }
    fields.push(access_picker(view, dialog, theme, cx).into_any_element());
    if let Some(target) = &resolved.target {
        match &resolved.back {
            Back::Offered => fields.push(
                back_row(
                    dialog,
                    tr!(
                        "Also link {target} back to {source}",
                        target = target.label,
                        source
                    ),
                    tr!(
                        "Agents on {target} can then work on {source} too.",
                        target = target.label,
                        source
                    ),
                    theme,
                    cx,
                )
                .into_any_element(),
            ),
            Back::Blocked(why) => fields.push(hint(why.clone(), theme).into_any_element()),
            Back::Hidden => {}
        }
    }
    let ready = resolved.ready && !busy;
    let buttons = vec![
        cancel_button(t("Cancel"), busy, theme, cx),
        dialogs::button(
            "link-submit",
            if busy {
                t("Linking…")
            } else {
                crate::i18n::meaning(0xa840_7ad2_baaf_4575, "Link")
            },
            true,
            !ready,
            theme,
        )
        .when(ready, |button| {
            button.on_click(cx.listener(|this, _, _, cx| submit_one(this, cx)))
        })
        .into_any_element(),
    ];
    let about = t(
        "Agents here can then launch, message and wait on threads there. It appears under Authorized clients in that environment's Sharing & access, where it can be revoked.",
    );
    card(&title, about, fields, buttons, theme, cx)
}

fn card(
    title: &str,
    about: &'static str,
    fields: Vec<AnyElement>,
    buttons: Vec<AnyElement>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let body = div()
        .id("link-fields")
        .min_h_0()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_4()
        .px_6()
        .py_1()
        .children(fields)
        .into_any_element();
    let header = wizard::header(title, Some(about.into_any_element()), None, theme);
    let children = vec![header, body, wizard::footer(buttons)];
    wizard::card("link-environments-card", 448., children, theme, cx)
}

fn cancel_button(
    label: &'static str,
    busy: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    dialogs::button("link-cancel", label, false, busy, theme)
        .when(!busy, |button| {
            button.on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
        })
        .into_any_element()
}

/// `linkDestination`: the origin a pairing code goes to, which a path or name in it can hide.
fn destination(address: &str) -> String {
    (url::Url::parse(address.trim()).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .map_or_else(
            || address.trim().to_owned(),
            |url| url.origin().ascii_serialization(),
        )
}

/// `LinkPairingWait`.
fn wait(
    resolved: &Resolved,
    waiting: &Pairing,
    busy: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Div {
    let target = resolved.target.as_ref();
    let (title, detail, retry, warning) = match waiting {
        Pairing::Away {
            title,
            detail,
            retry,
        } => (title.clone(), detail.clone(), *retry, true),
        _ => {
            let name = target.map_or("", |target| target.label.as_str());
            (
                tr!("Checking access on {target}…", target = name),
                None,
                None,
                false,
            )
        }
    };
    let key = target.and_then(|target| target.key);
    let action = retry.zip(key).map(|(retry, key)| {
        widgets::outline_button("link-reconnect", None, retry, true, theme)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.host.update(cx, |host, cx| {
                    if host.machine(key).saved.enabled {
                        host.retry(key, cx);
                    } else {
                        host.set_machine_enabled(key, true, cx);
                    }
                });
            }))
            .into_any_element()
    });
    let about = resolved.about.clone();
    let paste = widgets::ghost_button(
        "link-paste",
        None,
        Some(t("Use a pairing code instead").into()),
        24.,
        theme,
    )
    .text_color(theme.muted_foreground)
    .when(!busy, |button| {
        button.on_click(cx.listener(move |this, _, _, cx| {
            let about = about.clone();
            change_one(this, cx, |form| form.pasting = Some(about));
        }))
    });
    stack()
        .child(alert(title, detail, warning, action, theme))
        .child(div().flex().child(paste))
}

/// Why a link could not be made: the kind of failure in a few words, and the server's own.
#[derive(Clone, Debug)]
struct Failed {
    label: &'static str,
    detail: Option<String>,
}

const NO_CODE: Failed = Failed {
    label: "Could not get a pairing code there",
    detail: None,
};

/// Makes links on behalf of a dialog, outliving it.
#[derive(Clone)]
struct Linker {
    host: Entity<Session>,
    access: Access,
}

impl Linker {
    /// `mintPairingCodeOn`: a one-use code that only a link at this access can use.
    async fn mint(&self, machine: ServerKey, cx: &mut AsyncApp) -> Option<String> {
        let access = self.access.value();
        let media = self.host.update(cx, |host, _| {
            let machine = host.machine(machine);
            (machine.media().cloned()).filter(|_| machine.supports("peerLinkPairingCodes"))
        });
        let (base, token) = media?;
        let body = json!({ "label": "T3 Code link", "access": access, "purpose": "peer-link" });
        let request = crate::bridge::spawn(async move {
            t3_client::http::post_json(&base, &token, "/api/auth/pairing-token", &body)
                .await
                .ok()
        });
        let minted = request.await.flatten()?;
        let right = minted["purpose"] == "peer-link" && minted["access"] == access;
        minted["credential"]
            .as_str()
            .filter(|_| right)
            .map(str::to_owned)
    }

    async fn link(
        &self,
        source: ServerKey,
        urls: &[String],
        expected: Option<(String, String)>,
        code: String,
        cx: &mut AsyncApp,
    ) -> Result<Value, Failed> {
        let Some((url, more)) = urls.split_first() else {
            return Err(Failed {
                label: t("Unreachable"),
                detail: None,
            });
        };
        let mut payload = json!({
            "url": url,
            "pairingCode": code,
            "access": self.access.value(),
        });
        if !more.is_empty() {
            payload["alternateUrls"] = more.into();
        }
        if let Some((id, label)) = expected {
            payload["expectedEnvironmentId"] = id.into();
            payload["expectedLabel"] = label.into();
        }
        let answer = (self.host).update(cx, |host, _| {
            host.call_on(source, "peerLinks.link", payload)
        });
        answer.await.map_err(|failure| {
            // Only the linking machine's own error passes on: any other may carry the request.
            let error = match failure.error.map(|error| *error) {
                Some(RpcError::Other(error)) if error["_tag"] == "PeerLinkError" => error,
                _ => {
                    return Failed {
                        label: t("Could not link"),
                        detail: None,
                    };
                }
            };
            let label = match error["reason"].as_str() {
                _ if error["answeredAs"].is_string() => t("Another environment answered"),
                Some("unreachable" | "not_a_t3_environment") => t("Unreachable"),
                Some("pairing_rejected") => t("Pairing code refused"),
                _ => t("Could not link"),
            };
            Failed {
                label,
                detail: error["message"].as_str().map(str::to_owned),
            }
        })
    }

    /// `linkWithMintedCode`: links two of this app's machines, with a code from the target.
    async fn link_machines(
        &self,
        source: ServerKey,
        target: ServerKey,
        cx: &mut AsyncApp,
    ) -> Result<Value, Failed> {
        let (urls, expected) = self.host.update(cx, |host, _| {
            let machine = host.machine(target);
            let expected = (id_of(machine), machine.saved.label.clone());
            (reachable_urls(machine), expected)
        });
        let code = self.mint(target, cx).await.ok_or(NO_CODE)?;
        self.link(source, &urls, Some(expected), code, cx).await
    }

    /// `peerLinks.pairLink`: the addresses and the code, from the machine that links there.
    async fn pair_through(
        &self,
        via: ServerKey,
        environment_id: &str,
        cx: &mut AsyncApp,
    ) -> Option<(Vec<String>, String)> {
        let payload = json!({ "environmentId": environment_id, "access": self.access.value() });
        let answer = (self.host).update(cx, |host, _| {
            host.call_on(via, "peerLinks.pairLink", payload)
        });
        let answer = answer.await.ok()?;
        let urls = answer["urls"].as_array()?;
        let urls = urls.iter().filter_map(|url| Some(url.as_str()?.to_owned()));
        Some((urls.collect(), answer["credential"].as_str()?.to_owned()))
    }
}

fn submit_one(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(dialog) = view.links.dialog.clone().filter(|dialog| !dialog.busy) else {
        return;
    };
    let Form::One(form) = &dialog.form else {
        return;
    };
    let resolved = resolve(view, &dialog, form, cx);
    if !resolved.ready {
        return;
    }
    let linker = Linker {
        host: view.host.clone(),
        access: dialog.access,
    };
    let address = dialogs::text(view, ADDRESS).trim().to_owned();
    let code = dialogs::text(view, CODE).trim().to_owned();
    let named = |target: &Target| (target.environment_id.clone(), target.label.clone());
    let (urls, expected) = match (&resolved.target, &resolved.known) {
        (Some(target), _) if !resolved.needs_address => (target.urls.clone(), Some(named(target))),
        (_, Some(known)) => (known.urls.clone(), known.expected.clone()),
        _ => (vec![address], None),
    };
    let minting = (resolved.target.as_ref())
        .filter(|_| resolved.pairing == Pairing::Mint)
        .and_then(|target| target.key);
    let back = (dialog.back && resolved.back == Back::Offered)
        .then(|| resolved.target.clone())
        .flatten();
    let source = dialog.source;
    let source_label = view.host.read(cx).machine(source).saved.label.clone();
    if let Some(dialog) = &mut view.links.dialog {
        dialog.busy = true;
    }
    cx.notify();
    cx.spawn(async move |this, cx| {
        let linked = if let Some((via, id, label)) = &resolved.through {
            match linker.pair_through(*via, id, cx).await {
                Some((theirs, code)) => {
                    // A link the source has stays at its own addresses.
                    let own = resolved.known.as_ref().is_some_and(|known| known.saved);
                    let urls = if own { urls } else { theirs };
                    let expected = Some((id.clone(), label.clone()));
                    linker.link(source, &urls, expected, code, cx).await
                }
                None => {
                    let _ = this.update(cx, |this, cx| {
                        let via = this.host.read(cx).machine(*via).saved.label.clone();
                        toast(
                            Toast::new(
                                Kind::Error,
                                tr!(
                                    "{via} could not get a pairing code from {target}",
                                    via,
                                    target = label
                                ),
                            )
                            .description(t(
                                "Enter its address and a pairing code from it instead.",
                            )),
                            cx,
                        );
                        settle(this, cx);
                        change_one(this, cx, |form| {
                            form.via_failed.insert(id.clone());
                        });
                    });
                    return;
                }
            }
        } else if let Some(target) = minting {
            match linker.mint(target, cx).await {
                Some(code) => linker.link(source, &urls, expected, code, cx).await,
                None => {
                    let _ = this.update(cx, |this, cx| {
                        toast(
                            Toast::new(Kind::Error, t("Could not link the environment"))
                                .description(t("Could not get a pairing code there")),
                            cx,
                        );
                        settle(this, cx);
                        let id = id_of(this.host.read(cx).machine(target));
                        change_one(this, cx, |form| {
                            form.mint_failed.insert(id);
                        });
                    });
                    return;
                }
            }
        } else {
            linker.link(source, &urls, expected, code, cx).await
        };
        let linked = match linked {
            Ok(linked) => linked,
            Err(failed) => {
                let _ = this.update(cx, |this, cx| {
                    settle(this, cx);
                    let detail = failed.detail.unwrap_or_else(|| failed.label.into());
                    toast(
                        Toast::new(Kind::Error, t("Could not link the environment"))
                            .description(detail),
                        cx,
                    );
                });
                return;
            }
        };
        // The link back is its own link, made on the other machine. A typed address can answer as
        // another one: the picked one links back only if it did.
        let back = back
            .filter(|target| linked["environmentId"] == target.environment_id.as_str())
            .and_then(|target| target.key);
        let returned = match back {
            Some(target) => Some(linker.link_machines(target, source, cx).await),
            None => None,
        };
        let _ = this.update(cx, |this, cx| {
            settle(this, cx);
            wizard::close(this, cx);
            let target = linked["label"].as_str().unwrap_or_default();
            let title = if matches!(returned, Some(Ok(_))) {
                tr!(
                    "Linked {source} and {target} both ways",
                    source = source_label,
                    target
                )
            } else {
                tr!("Linked {target}", target)
            };
            toast(Toast::new(Kind::Success, title), cx);
            if let Some(Err(failed)) = returned {
                let title = tr!(
                    "Could not link {target} back to {source}",
                    target,
                    source = source_label
                );
                let detail = failed.detail.unwrap_or_else(|| failed.label.into());
                toast(Toast::new(Kind::Error, title).description(detail), cx);
            }
            for key in [Some(source), back].into_iter().flatten() {
                list(this, key, cx);
            }
        });
    })
    .detach();
}

/// The dialog can be changed and closed again.
fn settle(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    if let Some(dialog) = &mut view.links.dialog {
        dialog.busy = false;
    }
    cx.notify();
}

/// `linkBatchCandidates`: why a batch cannot link a machine.
fn blocked(
    view: &SettingsView,
    target: &Target,
    links: &Outgoing,
    cx: &gpui_kit::App,
) -> Option<&'static str> {
    let machine = view.host.read(cx).machine(target.key?);
    if !matches!(links, Outgoing::Loaded(_)) {
        Some(t("Not known yet whether it is linked"))
    } else if target.linked {
        Some(t("Already linked"))
    } else if !target.connected {
        Some(t("This app is not connected to it"))
    } else if !manages_access(machine) {
        Some(t("Your session there cannot create pairing codes"))
    } else if target.urls.is_empty() {
        Some(t("No address another machine can reach"))
    } else {
        None
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    crate::i18n::counted_as(
        count,
        &count.to_string(),
        &format!("{{n}} {one}"),
        &format!("{{n}} {many}"),
    )
}

/// `LinkSeveralEnvironmentsDialog`.
fn several_dialog(
    view: &mut SettingsView,
    dialog: &Dialog,
    form: &Several,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let host = view.host.read(cx);
    let source_machine = host.machine(dialog.source);
    let source = source_machine.saved.label.clone();
    let links = outgoing(view, source_machine);
    let machines: Vec<(ServerKey, Target)> = (targets(view, dialog.source, cx).into_iter())
        .filter_map(|target| Some((target.key?, target)))
        .filter(|(key, _)| form.only.as_ref().is_none_or(|only| only.contains(key)))
        .collect();
    let busy = dialog.busy;
    let done = |key: &ServerKey| matches!(form.outcomes.get(key), Some(Outcome::Linked { .. }));
    let selectable: Vec<ServerKey> = (machines.iter())
        .filter(|(key, target)| !done(key) && blocked(view, target, &links, cx).is_none())
        .map(|(key, _)| *key)
        .collect();
    let chosen: Vec<ServerKey> = (selectable.iter().copied())
        .filter(|key| form.picked.contains(key))
        .collect();
    let returnable: HashSet<ServerKey> = {
        let host = view.host.read(cx);
        let source = host.machine(dialog.source);
        let offers =
            |key: &ServerKey| back_offer(view, source, Some(host.machine(*key))) == Back::Offered;
        selectable.iter().copied().filter(offers).collect()
    };
    let returns = !returnable.is_empty();
    let one_way = chosen
        .iter()
        .filter(|key| !returnable.contains(key))
        .count();
    let mut fields: Vec<AnyElement> = Vec::new();
    if machines.is_empty() {
        let text = if form.only.is_some() {
            t("This app is not connected to any of the machines you picked.")
        } else {
            t("This app knows no other machines. Add them under Environments first.")
        };
        fields.push(
            div()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(text)
                .into_any_element(),
        );
    } else {
        let all = chosen.len() == selectable.len() && !selectable.is_empty();
        let toggle = !busy && !selectable.is_empty();
        let next: HashSet<ServerKey> = if all {
            HashSet::new()
        } else {
            selectable.iter().copied().collect()
        };
        let head = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(label(t("Machines"), theme))
            .child(
                widgets::ghost_button(
                    "link-select-all",
                    None,
                    Some(
                        if all {
                            crate::i18n::meaning(0x7a06_c344_a44a_1337, "Select none")
                        } else {
                            crate::i18n::meaning(0x9dd2_13c5_175c_8eca, "Select all")
                        }
                        .into(),
                    ),
                    24.,
                    theme,
                )
                .text_color(theme.muted_foreground)
                .when(!toggle, |button| button.opacity(0.64))
                .when(toggle, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        let next = next.clone();
                        change(this, cx, |dialog| {
                            if let Form::Several(form) = &mut dialog.form {
                                form.picked = next;
                            }
                        });
                    }))
                }),
            );
        let state = list_state(dialog.source, &links, theme, cx);
        let rows = machines.iter().enumerate().map(|(index, (key, target))| {
            let why = blocked(view, target, &links, cx);
            let checked = form.picked.contains(key) && why.is_none() && !done(key);
            let enabled = !busy && why.is_none() && !done(key);
            machine_row(
                *key,
                target,
                form.outcomes.get(key),
                why,
                (checked, enabled),
                theme,
                cx,
            )
            .when(index > 0, |row| row.border_t_1().border_color(theme.border))
        });
        let rows: Vec<_> = rows.collect();
        fields.push(
            stack()
                .child(head)
                .children(state)
                .child(
                    div()
                        .id("link-machines")
                        .max_h(dp(288.))
                        .overflow_y_scroll()
                        .rounded(dp(10.))
                        .border_1()
                        .border_color(theme.border)
                        .children(rows),
                )
                .into_any_element(),
        );
    }
    if form.unlisted > 0 {
        let text = tr!(
            "{count} machines need a pairing code, so they are not listed.",
            count = form.unlisted
        );
        fields.push(hint(text, theme).into_any_element());
    }
    if let Some(text) = summary(form).filter(|_| !busy) {
        fields.push(hint(text, theme).into_any_element());
    }
    fields.push(access_picker(view, dialog, theme, cx).into_any_element());
    if returns {
        let mut text = tr!("Agents there can then work on {source} too.", source);
        if dialog.back && one_way > 0 {
            let stays = crate::i18n::counted(
                one_way,
                "{n} machine stays one-way.",
                "{n} machines stay one-way.",
            );
            text = format!("{text} {stays}");
        }
        let title = tr!("Also link each machine back to {source}", source);
        fields.push(back_row(dialog, title, text, theme, cx).into_any_element());
    }
    let finished = !form.outcomes.is_empty();
    let mut buttons = vec![cancel_button(
        if finished { t("Done") } else { t("Cancel") },
        busy,
        theme,
        cx,
    )];
    if !finished || busy || !chosen.is_empty() {
        let ready = !busy && !chosen.is_empty();
        let text = if busy {
            t("Linking…").to_owned()
        } else {
            tr!(
                "Link {target}",
                target = plural(chosen.len(), "machine", "machines")
            )
        };
        let returning: HashSet<ServerKey> = (chosen.iter().copied())
            .filter(|key| dialog.back && returnable.contains(key))
            .collect();
        buttons.push(
            dialogs::button("link-submit", &text, true, !ready, theme)
                .when(ready, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        submit_several(this, chosen.clone(), returning.clone(), cx);
                    }))
                })
                .into_any_element(),
        );
    }
    let about = t(
        "Agents here can then launch, message and wait on threads on each machine you pick. Each appears under Authorized clients in that machine's Sharing & access, where it can be revoked.",
    );
    let title = tr!("Link several machines from {source}", source);
    card(&title, about, fields, buttons, theme, cx)
}

/// Why no machine can be picked yet, while the source's own links are not known.
fn list_state(
    source: ServerKey,
    links: &Outgoing,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<Div> {
    match links {
        Outgoing::Loaded(_) => None,
        Outgoing::Failed(error) => {
            let text = tr!(
                "Could not check which machines are already linked, so none can be picked: {error}",
                error
            );
            Some(
                hint(text, theme)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .text_color(theme.destructive)
                    .child(
                        widgets::outline_button("link-retry", None, t("Retry"), true, theme)
                            .on_click(cx.listener(move |this, _, _, cx| list(this, source, cx))),
                    ),
            )
        }
        _ => Some(hint(
            t("Checking which machines are already linked…"),
            theme,
        )),
    }
}

fn machine_row(
    key: ServerKey,
    target: &Target,
    outcome: Option<&Outcome>,
    why: Option<&'static str>,
    (checked, enabled): (bool, bool),
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Stateful<Div> {
    let mut problems: Vec<String> = Vec::new();
    let mut failed = false;
    let status = match outcome {
        Some(Outcome::Linking) => Some(t("Linking…")),
        Some(Outcome::Linked { back }) => Some(match back {
            None => crate::i18n::meaning(0x8461_2fad_bee5_4841, "Linked"),
            Some(Ok(())) => t("Linked both ways"),
            Some(Err(failure)) => {
                failed = true;
                let reason = failure.detail.as_deref().unwrap_or(failure.label);
                problems.push(tr!("Could not link back: {reason}", reason));
                t("Linked one way")
            }
        }),
        Some(Outcome::Failed(failure)) => {
            failed = true;
            problems.extend(failure.detail.clone());
            Some(failure.label)
        }
        None => why,
    };
    div()
        .id(SharedString::from(format!("link-machine-{key}")))
        .flex()
        .items_center()
        .gap(dp(10.))
        .px_3()
        .py_2()
        .text_sm()
        .line_height(dp(20.))
        .when(enabled, |row| {
            row.cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    change(this, cx, |dialog| {
                        if let Form::Several(form) = &mut dialog.form
                            && !form.picked.remove(&key)
                        {
                            form.picked.insert(key);
                        }
                    });
                }))
        })
        .child(checkbox(checked, !enabled, theme))
        .child(icon(target.icon, dp(16.), theme.muted_foreground))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(target.label.clone()),
                )
                .children(
                    problems
                        .into_iter()
                        .map(|problem| hint(problem, theme).text_color(theme.destructive)),
                ),
        )
        .children(status.map(|status| {
            hint(status, theme)
                .flex_none()
                .when(failed, |status| status.text_color(theme.destructive))
        }))
}

/// `linkBatchSummary`, in words.
fn summary(form: &Several) -> Option<String> {
    let total = form.outcomes.len();
    if total == 0 {
        return None;
    }
    let linked = (form.outcomes.values())
        .filter(|outcome| matches!(outcome, Outcome::Linked { .. }))
        .count();
    let one_way = (form.outcomes.values())
        .filter(|outcome| matches!(outcome, Outcome::Linked { back: Some(Err(_)) }))
        .count();
    let mut text = if linked == total {
        format!("Linked {}.", plural(linked, "machine", "machines"))
    } else {
        tr!(
            "Linked {linked} of {total}. The ones that failed stay selected, so you can try them again.",
            linked,
            total
        )
    };
    if one_way > 0 {
        let machines = crate::i18n::counted(
            one_way,
            "{n} machine could not link back.",
            "{n} machines could not link back.",
        );
        text = format!("{text} {machines}");
    }
    Some(text)
}

/// `runLinkBatch`: a few at a time, each on its own, so one failure stops only its machine.
fn submit_several(
    view: &mut SettingsView,
    chosen: Vec<ServerKey>,
    returning: HashSet<ServerKey>,
    cx: &mut Context<SettingsView>,
) {
    const AT_ONCE: usize = 4;
    let Some(dialog) = view.links.dialog.as_mut().filter(|dialog| !dialog.busy) else {
        return;
    };
    let source = dialog.source;
    let linker = Rc::new(Linker {
        host: view.host.clone(),
        access: dialog.access,
    });
    dialog.busy = true;
    if let Form::Several(form) = &mut dialog.form {
        let waiting = chosen.iter().map(|key| (*key, Outcome::Linking));
        form.outcomes.extend(waiting);
    }
    cx.notify();
    cx.spawn(async move |this, cx| {
        let links = chosen.into_iter().map(|target| {
            let (linker, this, mut cx) = (linker.clone(), this.clone(), cx.clone());
            let returns = returning.contains(&target);
            async move {
                let outcome = match linker.link_machines(source, target, &mut cx).await {
                    Err(failed) => Outcome::Failed(failed),
                    Ok(_) if !returns => Outcome::Linked { back: None },
                    Ok(_) => {
                        let back = linker.link_machines(target, source, &mut cx).await;
                        Outcome::Linked {
                            back: Some(back.map(|_| ())),
                        }
                    }
                };
                let _ = this.update(&mut cx, |this, cx| {
                    let dialog = this.links.dialog.as_mut();
                    if let Some(Form::Several(form)) = dialog.map(|dialog| &mut dialog.form) {
                        // What failed stays picked, so linking again retries only those.
                        if !matches!(outcome, Outcome::Failed(_)) {
                            form.picked.remove(&target);
                        }
                        form.outcomes.insert(target, outcome);
                    }
                    if returns {
                        list(this, target, cx);
                    }
                    cx.notify();
                });
            }
        });
        let () = futures_util::stream::iter(links)
            .buffer_unordered(AT_ONCE)
            .collect()
            .await;
        let _ = this.update(cx, |this, cx| {
            settle(this, cx);
            list(this, source, cx);
        });
    })
    .detach();
}
