//! Environments (`ConnectionsSettings view="environments"`): the machines this app is paired
//! with, how each is reached, and the dialogs that add, rename and forget them.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{ConnectionStatus, FailureReason};

use super::{dialogs, wizard};
use crate::environments::{self, route_label};
use crate::i18n::t;
use crate::menu::{self, HasSubmenus, Submenus};
use crate::prefs::dp;
use crate::session::Session;
use crate::session::diagnosis::{Diagnosis, Hop};
use crate::session::machine::{MACHINE_KINDS, Machine, kind_icon};
use crate::session::server_update::{Offer, Stage, Update, server_label};
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::toast::{Kind, Toast, show as toast};
use crate::ui::{Tipped, icon};

/// `ENVIRONMENT_NAME_MAX_LENGTH`.
const NAME_MAX: usize = 64;

const HOST: &str = "dialog-environment-host";
const CODE: &str = "dialog-environment-code";
const NAME: &str = "dialog-environment-name";
/// The machine a dialog is about.
const ABOUT: &str = "dialog-environment";
const BUSY: &str = "dialog-environment-busy";
const ERROR: &str = "dialog-error";

impl HasSubmenus for SettingsView {
    fn submenus(&mut self) -> &mut Submenus {
        &mut self.submenus
    }
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    super::links::follow(view, cx);
    let this_app = super::own_server::section(theme, cx);
    let list = view.unfolded.contains("environments-list");
    let mut content = if list {
        rows(view, theme, cx)
    } else {
        super::environments_map::render(view, theme, window, cx)
    };
    if list && content.is_empty() {
        let description = t("Click “Add environment” to pair another environment.");
        content.push(
            widgets::empty(
                "chevrons-left-right-ellipsis",
                t("No saved remote environments"),
                Some(description.into()),
                None,
                theme,
            )
            .into_any_element(),
        );
    }
    let machines = div()
        .flex()
        .flex_col()
        .gap(dp(10.))
        .child(header(list, theme, cx))
        .child(widgets::group(content, theme))
        .into_any_element();
    let mut sections: Vec<_> = this_app.into_iter().collect();
    sections.push(machines);
    if list {
        sections.extend(super::links::sections(view, theme, cx));
    }
    sections.extend(super::balancing::sections(view, theme, cx));
    sections
}

fn header(list: bool, theme: &Theme, cx: &Context<SettingsView>) -> Div {
    let toggle = |text: &'static str, to_list: bool| {
        let active = to_list == list;
        div()
            .id(text)
            .flex()
            .items_center()
            .h(dp(24.))
            .px(dp(11.))
            .rounded(dp(6.))
            .text_sm()
            .line_height(dp(20.))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .when(active, |toggle| {
                toggle
                    .bg(crate::diff::header::segmented_active(theme))
                    .shadow(widgets::shadow_xs(theme))
                    .text_color(theme.foreground)
            })
            .when(!active, |toggle| toggle.text_color(theme.muted_foreground))
            .on_click(cx.listener(move |this, _, _, cx| {
                if to_list {
                    this.unfolded.insert("environments-list".into());
                } else {
                    this.unfolded.remove("environments-list");
                }
                cx.notify();
            }))
            .child(text)
    };
    let title = div()
        .text_base()
        .line_height(dp(24.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(t("Environments"));
    let views = div()
        .flex()
        .gap(dp(2.))
        .p(dp(2.))
        .rounded(dp(8.))
        .bg(widgets::fade(theme.input, 0.4))
        .child(toggle(t("Map"), false))
        .child(toggle(t("List"), true));
    div()
        .flex()
        .items_center()
        .justify_between()
        .px_4()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(title)
                .child(views),
        )
        .child(
            widgets::ghost_muted_small("add-environment", "plus", t("Add environment"), theme)
                .on_click(cx.listener(|this, _, _, cx| open_add(this, None, cx))),
        )
}

/// Every machine but this computer's, which is listed only when it needs attention.
pub(super) fn is_listed(host: &Session, key: ServerKey) -> bool {
    let machine = host.machine(key);
    key != host.primary().key || !machine.saved.is_loopback() || machine.diagnosis().is_some()
}

/// `EnvironmentRow`: a machine the list leaves out, as the map's details show it.
pub(super) fn plain_row(machine: &Machine, theme: &Theme) -> AnyElement {
    let (status, _) = status(machine);
    let mut parts = vec![transport(machine), status];
    parts.extend(
        machine
            .server_version()
            .map(|version| format!("v{version}")),
    );
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_4()
        .py(dp(10.))
        .child(icon(machine.icon(), dp(16.), theme.muted_foreground))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(machine.saved.label.clone()),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(parts.join(" · ")),
                ),
        )
        .into_any_element()
}

fn rows(view: &mut SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> Vec<AnyElement> {
    let host = view.host.read(cx);
    let listed: Vec<(ServerKey, bool)> = (host.listed_machines().into_iter())
        .filter(|machine| is_listed(host, machine.key))
        .map(|machine| (machine.key, machine.saved.pinned))
        .collect();
    let heading = |text: &'static str| {
        div()
            .px_4()
            .py(dp(6.))
            .bg(widgets::fade(theme.muted, 0.2))
            .text_xs()
            .line_height(dp(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(text)
            .into_any_element()
    };
    let mut rows = Vec::new();
    for (index, (key, pinned)) in listed.iter().enumerate() {
        if *pinned && index == 0 {
            rows.push(heading(t("Pinned")));
        }
        if !pinned && index > 0 && listed[index - 1].1 {
            rows.push(heading(t("Other environments")));
        }
        rows.push(row(view, *key, theme, cx));
    }
    rows
}

/// `savedBackendStatus`: the word after the address, and whether it is an error.
pub(super) fn status(machine: &Machine) -> (String, bool) {
    if !machine.saved.enabled {
        return (
            crate::i18n::meaning(0x61f6_d6b3_d547_0ca7, "Off").into(),
            false,
        );
    }
    match &machine.status {
        ConnectionStatus::Connected { .. } => (t("Connected").into(), false),
        ConnectionStatus::Connecting => (t("Connecting").into(), false),
        ConnectionStatus::Reconnecting {
            failure: Some(error),
            ..
        } => (tr!("Reconnecting: {error}", error = error.detail), true),
        ConnectionStatus::Reconnecting { .. } => (t("Reconnecting").into(), true),
        ConnectionStatus::Blocked(error) if error.reason == FailureReason::Unsupported => {
            (t("Client not supported").into(), false)
        }
        ConnectionStatus::Blocked(error) => (
            tr!("Connection failed: {error}", error = error.detail),
            true,
        ),
        ConnectionStatus::Closed => (t("Not connected").into(), false),
    }
}

/// `connectionStatusText`, the status's tooltip.
pub(super) fn status_hint(machine: &Machine) -> String {
    if !machine.saved.enabled {
        return crate::i18n::meaning(0x5e0d_a5ab_b10c_02b6, "Switched off").into();
    }
    match &machine.status {
        ConnectionStatus::Connected { .. } => t("Connected").into(),
        ConnectionStatus::Connecting => t("Connecting...").into(),
        ConnectionStatus::Reconnecting {
            failure: Some(error),
            ..
        } => tr!(
            "Failed to connect. Reconnecting... Reason: {error}",
            error = error.detail
        ),
        ConnectionStatus::Reconnecting { .. } => t("Reconnecting...").into(),
        ConnectionStatus::Blocked(error) if error.reason == FailureReason::Unsupported => {
            error.detail.clone()
        }
        ConnectionStatus::Blocked(error) => {
            tr!("Connection failed. Reason: {error}", error = error.detail)
        }
        ConnectionStatus::Closed => t("Available").into(),
    }
}

/// `environmentTransportLabel`.
pub(super) fn transport(machine: &Machine) -> String {
    let routes = &machine.saved.routes;
    match (machine.route_in_use(), routes.as_slice()) {
        (Some(used), [_, _, ..]) => tr!("via {route}", route = route_label(used.as_str())),
        (None, [first, _, ..]) => route_label(&first.url),
        (_, [only]) => only.url.clone(),
        (_, []) => t("Remote link").into(),
    }
}

/// `text-xs` with a chevron that turns down while open.
fn disclosure(id: String, label: String, open: bool, theme: &Theme) -> Stateful<Div> {
    let ink = theme.foreground;
    div()
        .id(SharedString::from(id))
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(2.))
        .cursor_pointer()
        .hover(move |style| style.text_color(ink))
        .child(label)
        .child(icon(
            if open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            dp(12.),
            theme.muted_foreground,
        ))
}

fn dot() -> Div {
    div().flex_none().child("·")
}

/// `SavedBackendListRow`.
pub(super) fn row(
    view: &mut SettingsView,
    key: ServerKey,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let machine = view.host.read(cx).machine(key).clone();
    let label = machine.saved.label.clone();
    let muted = theme.muted_foreground;
    let unsupported = matches!(
        &machine.status,
        ConnectionStatus::Blocked(error) if error.reason == FailureReason::Unsupported
    );
    let too_old = matches!(
        &machine.status,
        ConnectionStatus::Blocked(error) if error.server_update_required
    );
    let enabled = machine.saved.enabled && !unsupported;
    let update = view.host.read(cx).server_update(key).cloned();
    let restarting =
        matches!(&update, Some(Update::Running(progress)) if progress.stage == Stage::Restarting);
    let diagnosis = machine.diagnosis().filter(|_| !restarting);
    let (status, failed) = if restarting {
        (t("Restarting").into(), false)
    } else {
        status(&machine)
    };
    let mut subtitle = transport(&machine);
    if diagnosis.is_none() {
        subtitle = format!("{subtitle} · {status}");
    }
    let mut hint = status_hint(&machine);
    if let Some(version) = machine.outdated_version() {
        if enabled {
            subtitle = format!("{subtitle} · {version}");
        }
        let ours = crate::VERSION;
        hint = format!(
            "{hint}\n{}",
            tr!(
                "Update available: {serverVersion} → {clientVersion}",
                serverVersion = version,
                clientVersion = ours
            )
        );
    }
    let [routes, permissions, details] =
        ["routes", "permissions", "diagnosis"].map(|part| format!("env-{part}-{key}"));
    let fold = |id: &String, label: String| {
        let (open, id) = (view.unfolded.contains(id), id.clone());
        disclosure(format!("{id}-toggle"), label, open, theme)
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(&id, cx)))
    };
    let route_count = match machine.saved.routes.len() {
        1 => t("Routes").to_owned(),
        count => tr!("{count} routes", count),
    };
    let line = div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_1()
        .child(
            div()
                .id(SharedString::from(format!("env-status-{key}")))
                .min_w_0()
                .truncate()
                .when(enabled && failed && diagnosis.is_none(), |text| {
                    text.text_color(theme.destructive)
                })
                .child(subtitle)
                .tip(hint),
        )
        .child(dot())
        .child(fold(&routes, route_count))
        .child(dot())
        .child(fold(&permissions, t("Permissions").into()));
    let text = div()
        .flex_1()
        .min_w_0()
        .text_xs()
        .line_height(dp(16.))
        .text_color(muted)
        .when(!enabled, |text| text.opacity(0.6))
        .child(
            div()
                .truncate()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(label),
        )
        .child(line)
        .children(
            diagnosis
                .as_ref()
                .map(|diagnosis| summary(diagnosis, fold(&details, t("Details").into()), theme)),
        )
        .children(
            update
                .as_ref()
                .map(|update| update_line(key, update, theme)),
        );
    if diagnosis.as_ref().is_some_and(|d| d.retry_at.is_some()) {
        super::tick(view, "environments-tick", cx);
    }
    let mut detail = Vec::new();
    if let Some(diagnosis) = diagnosis.filter(|_| view.unfolded.contains(&details)) {
        detail.push(diagnosis_panel(key, diagnosis, theme, cx));
    }
    if view.unfolded.contains(&routes) {
        detail.push(routes_list(&machine, theme, cx));
    }
    if view.unfolded.contains(&permissions) {
        let panel = super::connections::permissions(view, key, true, theme, cx);
        detail.push(
            div()
                .mt_2()
                .border_t_1()
                .border_color(widgets::fade(theme.border, 0.5))
                .child(panel)
                .into_any_element(),
        );
    }
    let group = SharedString::from(format!("env-row-{key}"));
    div()
        .group(group.clone())
        .px_4()
        .py(dp(10.))
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex_none()
                        .when(!enabled, |glyph| glyph.opacity(0.6))
                        .child(icon(machine.icon(), dp(16.), muted)),
                )
                .child(text)
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .children(
                            too_old
                                .then(|| outdated_action(&machine, update.as_ref(), theme, cx))
                                .flatten(),
                        )
                        .children(
                            (enabled && machine.is_connected())
                                .then(|| update_action(&machine, update.as_ref(), theme, cx))
                                .flatten(),
                        )
                        .child(pin(&machine, group, theme, cx))
                        // This computer's own server has its switch under "This app".
                        .children((!machine.saved.own).then(|| {
                            widgets::switch(
                                SharedString::from(format!("env-switch-{key}")),
                                enabled,
                                false,
                                theme,
                            )
                            .tip(if enabled {
                                t("Switch off")
                            } else {
                                t("Switch on")
                            })
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.host.update(cx, |host, cx| {
                                        if unsupported {
                                            host.retry(key, cx);
                                        } else {
                                            host.set_machine_enabled(key, !enabled, cx);
                                        }
                                    });
                                },
                            ))
                        }))
                        .child(more(view, &machine, true, theme, cx)),
                ),
        )
        .children((!detail.is_empty()).then(|| div().pl(dp(28.)).children(detail)))
        .into_any_element()
}

/// `ServerUpdateProgress`.
fn update_line(key: ServerKey, update: &Update, theme: &Theme) -> AnyElement {
    let line = |ink| {
        div()
            .flex()
            .min_w_0()
            .items_center()
            .gap_2()
            .mt_1()
            .max_w(dp(448.))
            .text_color(ink)
            .child(div().flex_none().size(dp(6.)).rounded_full().bg(ink))
    };
    match update {
        Update::Running(progress) => line(theme.foreground)
            .font_weight(FontWeight::MEDIUM)
            .child(progress.stage.label())
            .into_any_element(),
        Update::Failed { message, .. } => line(theme.destructive)
            .child(
                div()
                    .id(SharedString::from(format!("env-update-failed-{key}")))
                    .min_w_0()
                    .truncate()
                    .child(message.clone())
                    .tip(message.clone()),
            )
            .into_any_element(),
    }
}

/// `ServerUpdateAction` as an icon: updates an outdated server, or copies what does.
fn update_action(
    machine: &Machine,
    update: Option<&Update>,
    theme: &Theme,
    cx: &Context<SettingsView>,
) -> Option<AnyElement> {
    if matches!(update, Some(Update::Running(_))) {
        return None;
    }
    let key = machine.key;
    let button = || {
        widgets::ghost_muted_button(
            SharedString::from(format!("env-update-{key}")),
            Some("circle-arrow-up"),
            None,
            24.,
            theme,
        )
    };
    let locked = |why: SharedString| {
        let id = SharedString::from(format!("env-update-locked-{key}"));
        let held =
            crate::settings::lock::held(id.clone(), button().opacity(0.64).into_any_element());
        div().id(id).child(held).tip(why).into_any_element()
    };
    let retries = matches!(update, Some(Update::Failed { .. }));
    let action = match machine.update_offer()? {
        Offer::Managed(why) => return Some(locked(why)),
        Offer::Note(text) => return Some(note(text, theme)),
        Offer::Command(command, installed) => {
            let label = server_label(machine);
            button()
                .tip(if installed {
                    t("Copy update command")
                } else {
                    t("Copy relaunch command")
                })
                .on_click(move |_, _, cx| copy_command(&command, installed, &label, cx))
        }
        Offer::Update {
            relaunches,
            allowed,
        } => {
            let name = if retries {
                t("Retry update")
            } else {
                t("Update")
            };
            if !allowed {
                return Some(locked(name.into()));
            }
            button().tip(name).on_click(
                cx.listener(move |this, _, _, cx| update_server(this, key, relaunches, cx)),
            )
        }
    };
    Some(action.into_any_element())
}

/// `OutdatedServerUpdateAction`: for a server too old to connect to.
fn outdated_action(
    machine: &Machine,
    update: Option<&Update>,
    theme: &Theme,
    cx: &Context<SettingsView>,
) -> Option<AnyElement> {
    let key = machine.key;
    let label = match update {
        Some(Update::Running(_)) => return None,
        Some(Update::Failed { .. }) => t("Retry update"),
        None => crate::i18n::meaning(0x14eb31f3eb6dda11, "Update"),
    };
    let crosses = |version| crate::session::server_update::crosses_track(version, crate::VERSION);
    if machine.server_version().is_some_and(crosses) {
        return Some(note(
            t("Switch tracks in About → Update track").into(),
            theme,
        ));
    }
    let id = SharedString::from(format!("env-update-outdated-{key}"));
    let button = widgets::outline_button(id, None, label, true, theme);
    let update = cx.listener(move |this, _, _, cx| {
        this.host
            .update(cx, |host, cx| host.update_outdated_server(key, cx));
    });
    Some(button.on_click(update).into_any_element())
}

fn note(text: SharedString, theme: &Theme) -> AnyElement {
    let line = div().text_xs().line_height(dp(16.));
    line.text_color(theme.muted_foreground)
        .child(text)
        .into_any_element()
}

fn update_server(
    view: &mut SettingsView,
    key: ServerKey,
    relaunches: bool,
    cx: &mut Context<SettingsView>,
) {
    let run = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
        this.host
            .update(cx, |host, cx| host.update_server(key, true, cx));
    };
    if !relaunches {
        return run(view, cx);
    }
    let label = server_label(view.host.read(cx).machine(key));
    let (title, text) = crate::i18n::question(&tr!(
        "Update the T3 Code desktop app that runs the {serverLabel}? It will close and relaunch on that machine.",
        serverLabel = label
    ));
    view.confirm(title, text, run, cx);
}

fn copy_command(command: &str, installed: bool, label: &str, cx: &mut App) {
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(command.to_owned()));
    let (title, text) = if installed {
        (
            t("Update command copied"),
            tr!(
                "Run `{command}` on {serverLabel}, then restart t3 with your usual options.",
                command,
                serverLabel = label
            ),
        )
    } else {
        (
            t("Relaunch command copied"),
            tr!(
                "Stop t3 on {serverLabel}, then relaunch with `{command}` using the same subcommand and options. This does not update an installed t3 command.",
                command,
                serverLabel = label
            ),
        )
    };
    toast(Toast::new(Kind::Success, title).description(text), cx);
}

/// A pin that fills once set and turns into "unpin" under the pointer.
fn pin(
    machine: &Machine,
    row: SharedString,
    theme: &Theme,
    cx: &Context<SettingsView>,
) -> Stateful<Div> {
    let (key, pinned) = (machine.key, machine.saved.pinned);
    let group = SharedString::from(format!("env-pin-{key}"));
    let glyph = |name, ink| icon(name, dp(14.), ink).absolute().top(dp(5.)).left(dp(5.));
    let ink = theme.foreground;
    let quiet = theme.muted_foreground;
    let marks = if pinned {
        [
            glyph("pin-filled", ink).group_hover(group.clone(), |style| style.opacity(0.)),
            glyph("pin-off", quiet)
                .opacity(0.)
                .group_hover(group.clone(), |style| style.opacity(1.)),
        ]
    } else {
        [
            glyph("pin", widgets::fade(quiet, 0.55))
                .group_hover(row, move |style| style.text_color(quiet)),
            glyph("pin", ink)
                .opacity(0.)
                .group_hover(group.clone(), |style| style.opacity(1.)),
        ]
    };
    widgets::ghost_button(group.clone(), None, None, 24., theme)
        .group(group)
        .relative()
        .children(marks)
        .tip(if pinned { t("Unpin") } else { t("Pin") })
        .on_click(cx.listener(move |this, _, _, cx| toggle_pin(this, key, cx)))
}

fn toggle_pin(view: &mut SettingsView, key: ServerKey, cx: &mut Context<SettingsView>) {
    view.host.update(cx, |host, cx| {
        host.edit_machine(key, cx, |saved| saved.pinned = !saved.pinned);
    });
}

/// `environmentMcpUrl` for the route in use, else the first one.
fn mcp_url(machine: &Machine) -> Option<String> {
    let base = machine.server_url()?;
    Some(format!("{}/mcp", base.trim_end_matches('/')))
}

/// A machine's "…" menu: `full` in the list, only its looks on "Sharing & access".
pub(super) fn more(
    view: &SettingsView,
    machine: &Machine,
    full: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Div {
    let key = machine.key;
    let id = SharedString::from(format!("env-menu-{key}"));
    let open = view.open_menu.as_ref() == Some(&id);
    let trigger = widgets::ghost_button(id.clone(), Some("ellipsis"), None, 24., theme).on_click(
        cx.listener(move |this, _, _, cx| {
            this.submenus.close();
            this.toggle_menu(id.clone(), cx);
        }),
    );
    let popup = open.then(|| menu_popup(view, machine, full, theme, cx));
    div().relative().child(trigger).children(popup)
}

type Pick = fn(&mut SettingsView, ServerKey, &mut Context<SettingsView>);

fn menu_popup(
    view: &SettingsView,
    machine: &Machine,
    full: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let key = machine.key;
    let icons = icon_menu(view, machine, theme, cx);
    let ink = widgets::fade(theme.muted_foreground, 0.8);
    let act = |row: Stateful<Div>, pick: Pick| {
        row.on_hover(cx.listener(|this, hovered: &bool, _, cx| {
            if *hovered && this.submenus.open.is_some() {
                this.submenus.close();
                cx.notify();
            }
        }))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.open_menu = None;
            pick(this, key, cx);
            cx.notify();
        }))
    };
    let item = |glyph: Option<&'static str>, label: &'static str, pick: Pick| {
        let glyph = glyph.map(|name| icon(name, dp(16.), ink).mx(dp(-2.)));
        act(
            menu::row(label, theme)
                .children(glyph)
                .child(menu::Name(label.into())),
            pick,
        )
    };
    let pinned = machine.saved.pinned;
    let routes_open = view.unfolded.contains(&format!("env-routes-{key}"));
    let trace = machine.diagnosis().and_then(|d| d.trace_id);
    let rows = [
        item(
            Some(if pinned { "pin-off" } else { "pin" }),
            if pinned { t("Unpin") } else { t("Pin") },
            toggle_pin,
        )
        .into_any_element(),
        icons,
        item(Some("pencil"), t("Rename…"), open_rename).into_any_element(),
    ];
    let routes = item(
        Some("route"),
        if routes_open {
            t("Hide routes")
        } else {
            t("Routes")
        },
        |this, key, cx| this.toggle_fold(&format!("env-routes-{key}"), cx),
    );
    let mcp = mcp_url(machine).map(|_| item(None, t("Copy MCP URL"), copy_mcp_url));
    let trace = trace.map(|_| {
        item(None, t("Copy trace ID"), |this, key, cx| {
            let diagnosis = this.host.read(cx).machine(key).diagnosis();
            if let Some(trace) = diagnosis.and_then(|diagnosis| diagnosis.trace_id) {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(trace));
            }
        })
    });
    let remove = t("Remove from this device…");
    let remove = act(
        menu::danger_row(remove, theme).child(menu::Name(remove.into())),
        confirm_remove,
    );
    gpui_kit::deferred(
        div().absolute().top(dp(28.)).right_0().child(
            menu::surface(theme)
                .id("env-menu-popup")
                .whitespace_nowrap()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    if !this.submenus.pointer_inside() {
                        this.open_menu = None;
                        cx.notify();
                    }
                }))
                .on_escape(cx.listener(|this, (), _, cx| {
                    this.open_menu = None;
                    cx.notify();
                }))
                .children(rows)
                .when(full, |menu| {
                    menu.child(routes)
                        .children(mcp)
                        .children(trace)
                        .when(!machine.saved.own, |menu| {
                            menu.child(menu::separator(theme)).child(remove)
                        })
                }),
        ),
    )
    .with_priority(1)
    .into_any_element()
}

/// Why this app cannot change a machine's own settings now.
fn locked(view: &SettingsView, key: ServerKey, cx: &App) -> bool {
    view.host
        .read(cx)
        .machine(key)
        .grants
        .deny("settings:write")
}

/// `EnvironmentIconMenu`.
fn icon_menu(
    view: &SettingsView,
    machine: &Machine,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let key = machine.key;
    let lock = if !machine.is_connected() {
        Some(t("Connect to this environment to change its icon."))
    } else if locked(view, key, cx) {
        Some(t(
            "Your session on this environment cannot change its settings.",
        ))
    } else {
        None
    };
    let detected = machine.server_config["environment"]["platform"]["machine"].as_str();
    let note = detected.map_or("default", |_| "detected");
    let detected = detected.unwrap_or("server").to_owned();
    let current = machine.kind().to_owned();
    let ink = widgets::fade(theme.muted_foreground, 0.8);
    menu::sub(
        "environment-icon",
        &view.submenus,
        icon(machine.icon(), dp(16.), ink)
            .mx(dp(-2.))
            .into_any_element(),
        menu::Name(t("Icon").into()),
        None,
        theme,
        cx,
        |cx| {
            let mut rows = Vec::new();
            if let Some(lock) = lock {
                rows.push(menu::disabled_row(lock, theme));
                rows.push(menu::separator(theme).into_any_element());
            }
            for (kind, label) in MACHINE_KINDS {
                let is_detected = kind == detected;
                let content = div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(icon(kind_icon(kind), dp(14.), theme.foreground))
                    .child(div().flex_1().child(t(label)))
                    .children(is_detected.then(|| menu::value(note, theme)));
                let row = menu::radio_row(kind, content, kind == current, theme);
                rows.push(if lock.is_some() {
                    row.opacity(0.64).cursor_default().into_any_element()
                } else {
                    row.on_click(cx.listener(move |this, _, _, cx| {
                        this.open_menu = None;
                        let value = if is_detected {
                            Value::Null
                        } else {
                            Value::from(kind)
                        };
                        let patch = json!({ "environmentIcon": value });
                        this.save_on(vec![key], patch, cx, |_, _, _| {});
                    }))
                    .into_any_element()
                });
            }
            rows
        },
    )
}

fn copy_mcp_url(view: &mut SettingsView, key: ServerKey, cx: &mut Context<SettingsView>) {
    let Some(url) = mcp_url(view.host.read(cx).machine(key)) else {
        return;
    };
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(url.clone()));
    toast(
        Toast::new(Kind::Success, t("MCP URL copied")).description(tr!(
            "Add it to an agent, e.g. claude mcp add --transport http t3 {url}",
            url
        )),
        cx,
    );
}

fn confirm_remove(view: &mut SettingsView, key: ServerKey, cx: &mut Context<SettingsView>) {
    let label = view.host.read(cx).machine(key).saved.label.clone();
    let (title, text) = crate::i18n::question(&tr!(
        "Remove {environment} from this device?\nThis forgets its pairing, credentials, and cached threads here. Switch it off instead to keep it saved.",
        environment = label
    ));
    view.confirm(
        title,
        text,
        move |this, cx| {
            this.host
                .update(cx, |host, cx| host.remove_machine(key, cx));
        },
        cx,
    );
}

/// `ConnectionDiagnosisSummary`: the failure, when it is tried again, and Details.
fn summary(diagnosis: &Diagnosis, details: Stateful<Div>, theme: &Theme) -> Div {
    let mut parts = Vec::new();
    if let Some(at) = diagnosis.retry_at {
        let left = crate::time::unix_ms(at) - crate::time::now_ms();
        parts.push(if left > 0 {
            tr!("retrying in {seconds}s", seconds = (left + 999) / 1000)
        } else {
            "retrying".into()
        });
    }
    if diagnosis.attempt > 0 {
        parts.push(tr!("attempt {}", _ = diagnosis.attempt));
    }
    div()
        .child(
            div()
                .text_color(theme.destructive)
                .child(diagnosis.headline.clone()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .children(
                    parts
                        .into_iter()
                        .flat_map(|part| [div().child(part), dot()]),
                )
                .child(details),
        )
}

/// `ConnectionDiagnosisPanel`.
fn diagnosis_panel(
    key: ServerKey,
    diagnosis: Diagnosis,
    theme: &Theme,
    cx: &Context<SettingsView>,
) -> AnyElement {
    let muted = theme.muted_foreground;
    let hops = diagnosis.hops.iter().map(|(label, result)| {
        let (mark, note, ink) = match result {
            Hop::Failed => ("✕", t("Failed"), theme.destructive),
            Hop::Unchecked => ("–", t("Not checked"), muted),
        };
        div()
            .flex()
            .gap_2()
            .text_color(ink)
            .child(div().w(dp(12.)).text_center().child(mark))
            .child(label.clone())
            .child(note)
    });
    let steps = diagnosis.steps.iter().enumerate().map(|(index, step)| {
        div()
            .flex()
            .child(
                div()
                    .w(dp(16.))
                    .flex_none()
                    .child(format!("{}.", index + 1)),
            )
            .child(div().flex_1().min_w_0().child(step.clone()))
    });
    // The labels share one column, as wide as the longest.
    let (labels, values): (Vec<_>, Vec<_>) = diagnosis.facts.iter().cloned().unzip();
    let facts =
        div()
            .font_family(crate::prefs::mono_font())
            .children(labels.into_iter().zip(values).map(|(label, value)| {
                div()
                    .flex()
                    .gap_3()
                    .child(div().w(dp(87.)).flex_none().child(label))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(theme.foreground)
                            .child(value),
                    )
            }));
    let button = |id: &'static str, label: &'static str| {
        widgets::outline_button(
            SharedString::from(format!("{id}-{key}")),
            None,
            label,
            true,
            theme,
        )
    };
    div()
        .mt_2()
        .pt_2()
        .flex()
        .flex_col()
        .gap_3()
        .border_t_1()
        .border_color(widgets::fade(theme.border, 0.5))
        .text_xs()
        .line_height(dp(16.))
        .text_color(muted)
        .child(div().flex().flex_col().gap(dp(2.)).children(hops))
        .child(
            div()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(t("What to try")),
                )
                .children(steps),
        )
        .child(facts)
        .child(
            div()
                .flex()
                .gap_2()
                .child(button("env-retry", t("Retry now")).on_click(cx.listener(
                    move |this, _, _, cx| this.host.update(cx, |host, cx| host.retry(key, cx)),
                )))
                .child(
                    button("env-copy-diagnostics", t("Copy diagnostics")).on_click(cx.listener(
                        move |this, _, _, cx| {
                            let machine = this.host.read(cx).machine(key);
                            if let Some(diagnosis) = machine.diagnosis() {
                                let text = diagnosis.text(machine.environment_label());
                                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                            }
                        },
                    )),
                ),
        )
        .into_any_element()
}

/// A route on its way to another place in its machine's list.
struct DragRoute {
    machine: ServerKey,
    index: usize,
    label: SharedString,
}

struct DraggedRoute(SharedString);

impl Render for DraggedRoute {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = crate::ui::theme(cx);
        crate::assets::base_text(div())
            .font_family(crate::prefs::ui_font())
            .px_2()
            .py_2()
            .rounded(dp(6.))
            .bg(theme.background)
            .shadow_md()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(self.0.clone())
    }
}

/// `EnvironmentRoutesList`: the addresses in the order they are tried.
fn routes_list(machine: &Machine, theme: &Theme, cx: &Context<SettingsView>) -> AnyElement {
    let key = machine.key;
    let muted = theme.muted_foreground;
    let removable = machine.saved.routes.len() > 1;
    let used = machine.route_in_use().map(url::Url::as_str);
    let success = crate::device_setup::success();
    let chip = |text: &'static str, ink, fill| {
        div()
            .px_1()
            .rounded(dp(4.))
            .bg(fill)
            .text_size(dp(11.))
            .line_height(dp(16.))
            .font_weight(FontWeight::NORMAL)
            .text_color(ink)
            .child(text)
    };
    let small = |text: String| {
        div()
            .truncate()
            .text_size(dp(11.))
            .line_height(dp(16.))
            .text_color(muted)
            .child(text)
    };
    let rows = machine
        .saved
        .routes
        .iter()
        .enumerate()
        .map(|(index, route)| {
            let label = SharedString::from(route_label(&route.url));
            let in_use = used.is_some_and(|used| environments::same_address(used, &route.url));
            let refused = machine.is_refused(&route.url);
            let title =
                div()
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(label.clone())
                    .children(in_use.then(|| {
                        chip(t("In use"), theme.success_foreground, success.opacity(0.12))
                    }))
                    .children(refused.then(|| {
                        let fill = theme.destructive.opacity(0.08);
                        chip(t("Sign-in refused"), theme.error_foreground, fill)
                    }));
            let hint = t(
                "The host refused this device's sign-in. Pair this address again with Add route.",
            );
            let ink = theme.foreground;
            let line = theme.primary;
            let grip = div()
                .id("grip")
                .flex()
                .flex_none()
                .size(dp(24.))
                .items_center()
                .justify_center()
                .rounded(dp(4.))
                .cursor_grab()
                .child(
                    icon("grip-vertical", dp(14.), widgets::fade(muted, 0.7))
                        .hover(move |style| style.text_color(ink)),
                )
                .on_drag(
                    DragRoute {
                        machine: key,
                        index,
                        label: label.clone(),
                    },
                    |dragged, _, _, cx| cx.new(|_| DraggedRoute(dragged.label.clone())),
                );
            div()
                .id(SharedString::from(format!("env-route-{key}-{index}")))
                .flex()
                .items_center()
                .gap_2()
                .py_2()
                .drag_over::<DragRoute>(move |style, dragged, _, _| {
                    if dragged.machine != key || dragged.index == index {
                        style
                    } else if dragged.index < index {
                        style.border_b_1().border_color(line)
                    } else {
                        style.border_t_1().border_color(line)
                    }
                })
                .on_drop(cx.listener(move |this, dragged: &DragRoute, _, cx| {
                    if dragged.machine == key && dragged.index != index {
                        let from = dragged.index;
                        this.host.update(cx, |host, cx| {
                            host.edit_machine(key, cx, |saved| {
                                let route = saved.routes.remove(from);
                                saved.routes.insert(index, route);
                            });
                        });
                    }
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(title)
                        .child(small(route.url.clone()))
                        .children(refused.then(|| small(hint.into()))),
                )
                .child(grip)
                .children(removable.then(|| {
                    let url = route.url.clone();
                    widgets::ghost_button(
                        SharedString::from(format!("env-route-remove-{key}-{index}")),
                        None,
                        None,
                        24.,
                        theme,
                    )
                    .child(icon("x", dp(12.), muted))
                    .tip(t("Remove route"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let removed = url.clone();
                        this.confirm(
                            tr!("Remove {route} route?", route = label),
                            url.clone(),
                            move |this, cx| {
                                this.host.update(cx, |host, cx| {
                                    host.edit_machine(key, cx, |saved| {
                                        saved.routes.retain(|route| route.url != removed);
                                    });
                                });
                            },
                            cx,
                        );
                    }))
                }))
        });
    div()
        .mt_2()
        .py_2()
        .border_t_1()
        .border_color(widgets::fade(theme.border, 0.5))
        .children(rows)
        .child(
            div().flex().ml(dp(-6.)).pt_1().child(
                widgets::ghost_muted_button(
                    SharedString::from(format!("env-add-route-{key}")),
                    None,
                    None,
                    24.,
                    theme,
                )
                .w_auto()
                .px_2()
                .child(icon("plus", dp(12.), muted))
                .child(t("Add route"))
                .on_click(cx.listener(move |this, _, _, cx| open_add(this, Some(key), cx))),
            ),
        )
        .into_any_element()
}

/// Opens `AddEnvironmentDialog`, for another route to `route_of` when that is set.
pub(super) fn open_add(
    view: &mut SettingsView,
    route_of: Option<ServerKey>,
    cx: &mut Context<SettingsView>,
) {
    wizard::close(view, cx);
    if let Some(key) = route_of {
        dialogs::put(view, ABOUT, key);
    }
    wizard::open(view, "add-environment", cx);
}

/// The same dialog for a machine known only by its address.
pub(super) fn open_add_at(
    view: &mut SettingsView,
    address: Option<&str>,
    cx: &mut Context<SettingsView>,
) {
    open_add(view, None, cx);
    if let Some(address) = address {
        dialogs::put(view, HOST, address);
    }
}

fn about(view: &SettingsView) -> Option<ServerKey> {
    let key = view.scratch.get(ABOUT)?.as_u64()?;
    ServerKey::try_from(key).ok()
}

/// `AddEnvironmentDialog`.
pub(super) fn add_dialog(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let route_of = about(view).map(|key| view.host.read(cx).machine(key).saved.label.clone());
    let busy = view.scratch.contains_key(BUSY);
    // A whole pairing link pasted as the host is taken apart into both fields.
    if let Some((host, code)) = environments::parse_link(&dialogs::text(view, HOST)) {
        for (field, value) in [(HOST, host), (CODE, code)] {
            dialogs::put(view, field, value.clone());
            if let Some(input) = view.inputs.get(field).cloned() {
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
    }
    let host = dialogs::input(
        view,
        HOST,
        "backend.example.com",
        false,
        busy,
        theme,
        window,
        cx,
    );
    let code = dialogs::input(view, CODE, t("PAIRCODE"), false, busy, theme, window, cx);
    let label = |text: &'static str| {
        div()
            .mb(dp(6.))
            .text_xs()
            .line_height(dp(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(text)
    };
    let mode = div()
        .flex()
        .items_start()
        .gap_3()
        .min_h(dp(96.))
        .p(dp(16.))
        .rounded(dp(10.))
        .border_1()
        .border_color(widgets::fade(theme.primary, 0.5))
        .bg(widgets::fade(theme.primary, 0.05))
        .child(
            div()
                .mt(dp(2.))
                .flex()
                .flex_none()
                .size(dp(32.))
                .items_center()
                .justify_center()
                .rounded(dp(8.))
                .border_1()
                .border_color(widgets::fade(theme.primary, 0.3))
                .bg(widgets::fade(theme.primary, 0.1))
                .child(icon("chevrons-left-right-ellipsis", dp(16.), theme.primary)),
        )
        .child(
            div()
                .min_w_0()
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(t("Remote link")),
                )
                .child(
                    div()
                        .mt_1()
                        .text_xs()
                        .line_height(dp(19.5))
                        .text_color(theme.muted_foreground)
                        .child(t("Enter a backend host and pairing code.")),
                ),
        );
    let error = Some(dialogs::text(view, ERROR)).filter(|error| !error.is_empty());
    let submit = widgets::full_size(widgets::outline_button(
        "add-environment-submit",
        Some("plus"),
        match (busy, &route_of) {
            (true, _) => t("Adding…"),
            (_, Some(_)) => t("Add route"),
            _ => t("Add environment"),
        },
        false,
        theme,
    ))
    .w_full()
    .when(busy, |button| button.opacity(0.64))
    .when(!busy, |button| {
        button.on_click(cx.listener(|this, _, _, cx| add(this, cx)))
    });
    let fields = div()
        .flex()
        .flex_col()
        .gap_4()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .gap_3()
                        .child(div().flex_1().min_w_0().child(label(t("Host"))).child(host))
                        .child(
                            div()
                                .w(dp(160.))
                                .flex_none()
                                .child(label(t("Pairing code")))
                                .child(code),
                        ),
                )
                .child(
                    div()
                        .text_size(dp(11.))
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(t(
                            "Paste a full pairing URL here to fill both fields automatically.",
                        )),
                ),
        )
        .children(error.map(|error| {
            div()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.destructive)
                .child(error)
        }))
        .child(submit);
    let (title, description) = match route_of {
        Some(label) => (
            tr!("Add a route to {environment}", environment = label),
            t(
                "Pair this machine again over another address, such as its Tailscale name. It joins the existing routes instead of adding a second machine.",
            ),
        ),
        None => (
            t("Add Environment").into(),
            t("Pair another environment to this client."),
        ),
    };
    let body = div()
        .flex()
        .flex_col()
        .gap_4()
        .px_6()
        .pt_1()
        .pb_6()
        // `sm:grid-cols-2`, with one way to add a machine.
        .child(
            div()
                .flex()
                .gap_3()
                .child(div().flex_1().child(mode))
                .child(div().flex_1()),
        )
        .child(fields)
        .into_any_element();
    let header = wizard::header(&title, Some(description.into_any_element()), None, theme);
    wizard::card("add-environment-card", 768., vec![header, body], theme, cx)
}

fn add(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let refuse = |view: &mut SettingsView, message: String, cx: &mut Context<SettingsView>| {
        dialogs::put(view, ERROR, message.clone());
        toast(
            Toast::new(Kind::Error, t("Could not add backend")).description(message),
            cx,
        );
        cx.notify();
    };
    view.scratch.remove(ERROR);
    let (host, code) = (dialogs::text(view, HOST), dialogs::text(view, CODE));
    let (host, code) = match environments::pairing_fields(&host, &code) {
        Ok(fields) => fields,
        Err(message) => return refuse(view, message.into(), cx),
    };
    let route_of = about(view);
    // Tells this attempt from one of a dialog closed and opened again meanwhile.
    let attempt = Value::from(crate::time::now_ms());
    view.scratch.insert(BUSY.into(), attempt.clone());
    cx.notify();
    let added = view.host.update(cx, |host_session, cx| {
        host_session.add_environment(host, code, route_of, cx)
    });
    cx.spawn(async move |this, cx| {
        let result = added.await;
        let _ = this.update(cx, |this, cx| {
            let open = this.scratch.get(BUSY) == Some(&attempt);
            if open {
                this.scratch.remove(BUSY);
            }
            match result {
                Ok(label) if open => {
                    wizard::close(this, cx);
                    let (title, description) = match route_of {
                        Some(_) => (
                            t("Route added"),
                            tr!(
                                "{environment} now has another way to connect.",
                                environment = label
                            ),
                        ),
                        None => (
                            t("Backend added"),
                            t("The environment is saved and will reconnect on app startup.").into(),
                        ),
                    };
                    toast(
                        Toast::new(Kind::Success, title).description(description),
                        cx,
                    );
                }
                Ok(_) => {}
                Err(error) => refuse(this, error, cx),
            }
            cx.notify();
        });
    })
    .detach();
}

fn open_rename(view: &mut SettingsView, key: ServerKey, cx: &mut Context<SettingsView>) {
    wizard::close(view, cx);
    let label = view.host.read(cx).machine(key).saved.label.clone();
    dialogs::put(view, ABOUT, key);
    dialogs::put(view, NAME, label);
    wizard::open(view, "rename-environment", cx);
}

/// The new name, when it can be saved.
fn new_name(view: &SettingsView, cx: &App) -> Option<(ServerKey, String)> {
    let key = about(view)?;
    let name = dialogs::text(view, NAME).trim().to_owned();
    let current = &view.host.read(cx).machine(key).saved.label;
    (rename_blocked(view, key, cx).is_none()
        && !view.scratch.contains_key(BUSY)
        && name != *current
        && name.chars().count() <= NAME_MAX)
        .then_some((key, name))
}

fn rename_blocked(view: &SettingsView, key: ServerKey, cx: &App) -> Option<&'static str> {
    let machine = view.host.read(cx).machine(key);
    if !machine.is_connected() {
        Some(t("Connect to this environment to rename it."))
    } else if !machine.supports("environmentName") {
        Some(t("Update T3 Code on this environment to rename it."))
    } else if locked(view, key, cx) {
        Some(t(
            "Your session on this environment cannot change its settings.",
        ))
    } else {
        None
    }
}

/// `RenameEnvironmentDialog`.
pub(super) fn rename_dialog(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let blocked = about(view).and_then(|key| rename_blocked(view, key, cx));
    let busy = view.scratch.contains_key(BUSY);
    let fresh = !view.inputs.contains_key(NAME);
    let disabled = busy || blocked.is_some();
    let input = dialogs::input(
        view,
        NAME,
        t("Machine name"),
        false,
        disabled,
        theme,
        window,
        cx,
    );
    if fresh && let Some(state) = view.inputs.get(NAME).cloned() {
        state.update(cx, |state, cx| state.focus(window, cx));
        view.field_subscriptions.push(cx.subscribe_in(
            &state,
            window,
            |this, _, event: &gpui_kit::component::input::InputEvent, _, cx| {
                if matches!(
                    event,
                    gpui_kit::component::input::InputEvent::PressEnter { .. }
                ) {
                    rename(this, cx);
                }
            },
        ));
    }
    let body = div()
        .flex()
        .flex_col()
        .gap(dp(6.))
        .px_6()
        .pt_1()
        .pb_6()
        .child(dialogs::labeled(t("Name"), input, theme))
        .children(blocked.map(|blocked| {
            div()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(blocked)
        }))
        .into_any_element();
    let can_save = new_name(view, cx).is_some();
    let buttons = vec![
        dialogs::button("rename-cancel", t("Cancel"), false, false, theme)
            .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            .into_any_element(),
        dialogs::button(
            "rename-save",
            if busy { t("Saving…") } else { t("Save") },
            true,
            !can_save,
            theme,
        )
        .on_click(cx.listener(|this, _, _, cx| rename(this, cx)))
        .into_any_element(),
    ];
    wizard::card(
        "rename-environment-card",
        448.,
        vec![
            wizard::header("Rename environment", None, None, theme),
            body,
            wizard::bordered_footer(buttons, theme),
        ],
        theme,
        cx,
    )
}

fn rename(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some((key, name)) = new_name(view, cx) else {
        return;
    };
    view.scratch.insert(BUSY.into(), Value::Bool(true));
    let patch = json!({ "environmentName": name });
    view.save_on(vec![key], patch, cx, move |this, saved, cx| {
        this.scratch.remove(BUSY);
        if saved && about(this) == Some(key) {
            wizard::close(this, cx);
        }
    });
}
