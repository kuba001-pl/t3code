//! What the servers behind the composer are doing: the update of the one it sends to
//! (`useSystemComposerBanners`), and those of the machines auto balance chooses from
//! (`useAutoBalanceUpdateBanner`).

use gpui_kit::{
    App, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, deferred, div,
};
use serde_json::json;
use t3_client::t3_protocol::shell::ServerKey;

use super::{Composer, Tint, notice_button, notice_dismiss, notice_row};
use crate::i18n::{meaning, t};
use crate::prefs::dp;
use crate::session::Session;
use crate::session::machine::Machine;
use crate::session::server_update::{Offer, Update, server_label};
use crate::settings::store;
use crate::theme::Theme;
use crate::ui::Tipped as _;

/// Machines whose desktop app would close, asked about first.
pub struct ConfirmServerUpdate {
    pub question: String,
    pub keys: Vec<ServerKey>,
    pub single: bool,
}

impl gpui_kit::EventEmitter<ConfirmServerUpdate> for Session {}

/// The versions nobody wants to hear of again (`versionSkew.ts`).
const DISMISSED: &str = "versionMismatchDismissals";

fn dismissal(machine: &Machine) -> Option<String> {
    let version = machine.outdated_version()?;
    let id = machine.environment_id()?;
    Some(format!("{id}:{}:{version}", env!("CARGO_PKG_VERSION")))
}

fn is_dismissed(machine: &Machine, cx: &App) -> bool {
    let list = store::client_read(DISMISSED, cx);
    let list = list.as_array().map_or(&[][..], Vec::as_slice);
    dismissal(machine).is_some_and(|key| list.iter().any(|item| *item == key.as_str()))
}

/// Updates the machines, after a question if a desktop app closes for it.
fn update(session: &mut Session, keys: Vec<ServerKey>, single: bool, cx: &mut Context<Session>) {
    let closing: Vec<String> = (keys.iter())
        .map(|key| session.machine(*key))
        .filter(|machine| {
            matches!(
                machine.update_offer(),
                Some(Offer::Update {
                    relaunches: true,
                    ..
                })
            )
        })
        .map(|machine| {
            if single {
                server_label(machine)
            } else {
                machine.saved.label.clone()
            }
        })
        .collect();
    if closing.is_empty() {
        for key in keys {
            session.update_server(key, single, cx);
        }
        return;
    }
    let question = if single {
        tr!(
            "Update the T3 Code desktop app that runs the {serverLabel}? It will close and relaunch on that machine.",
            serverLabel = closing[0]
        )
    } else {
        tr!(
            "Update the T3 Code desktop apps on {servers}? They will close and relaunch on those machines.",
            servers = closing.join(", ")
        )
    };
    cx.emit(ConfirmServerUpdate {
        question,
        keys,
        single,
    });
}

struct Listed<'a> {
    machine: &'a Machine,
    update: Option<&'a Update>,
    /// Another machine has to be told by hand.
    updates_itself: bool,
}

impl Composer {
    pub(super) fn server_notice(&self, theme: &Theme, cx: &Context<Self>) -> Option<(Div, Tint)> {
        let session = self.session.read(cx);
        let balanced = session.balanced_machines(cx);
        if !balanced.is_empty() {
            return self.balanced_notice(&balanced, theme, cx);
        }
        let key = session.key;
        let named = session.has_several_machines();
        let environment = session.environment_label().to_owned();
        match session.server_update(key)? {
            Update::Running(stage) => {
                let title = if named {
                    tr!("Updating {environment} server", environment)
                } else {
                    t("Updating server").to_owned()
                };
                let row = notice_row("download", title, stage.label(), div(), theme);
                Some((row, Tint::none(theme)))
            }
            Update::Failed {
                dismissed: true, ..
            } => None,
            Update::Failed { message, .. } => {
                let title = if named {
                    tr!("Could not update {environment} server", environment)
                } else {
                    t("Could not update server").to_owned()
                };
                let offer = session.machine(key).update_offer();
                let again = matches!(offer, Some(Offer::Update { allowed: true, .. })).then(|| {
                    let label = meaning(0x56f4_a07d_3a11_1330, "Retry");
                    notice_button("retry-server-update", label, theme).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.session
                                .update(cx, |session, cx| update(session, vec![key], true, cx));
                        },
                    ))
                });
                let dismiss = notice_dismiss("dismiss-update", t("Dismiss update notice"), theme)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.session.update(cx, |session, cx| {
                            session.dismiss_update_failure(key, cx);
                        });
                    }));
                let actions = div().flex().flex_none().children(again).child(dismiss);
                let row = notice_row("circle-alert", title, message.clone(), actions, theme);
                Some((row, Tint::of(theme.destructive, 0.32, theme)))
            }
        }
    }

    fn balanced_notice(
        &self,
        keys: &[ServerKey],
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<(Div, Tint)> {
        let session = self.session.read(cx);
        let machines: Vec<Listed> = (keys.iter())
            .filter_map(|key| {
                let machine = session.machine(*key);
                let update = session.server_update(*key);
                let quiet = match update {
                    Some(Update::Failed { dismissed, .. }) => *dismissed,
                    Some(Update::Running(_)) => false,
                    None => machine.outdated_version().is_none() || is_dismissed(machine, cx),
                };
                (!quiet).then(|| Listed {
                    machine,
                    update,
                    updates_itself: machine.updates_itself(),
                })
            })
            .collect();
        if machines.is_empty() {
            return None;
        }
        let of = |wanted: fn(&Update) -> bool| {
            let updates = machines.iter().filter_map(|listed| listed.update);
            updates.filter(|update| wanted(update)).count()
        };
        let running = of(|update| matches!(update, Update::Running(_)));
        let failed = of(|update| matches!(update, Update::Failed { .. }));
        let by_hand = (machines.iter())
            .filter(|listed| !listed.updates_itself)
            .count();
        let targets: Vec<ServerKey> = (machines.iter())
            .filter(|listed| {
                listed.machine.is_connected()
                    && !matches!(listed.update, Some(Update::Running(_)))
                    && matches!(
                        listed.machine.update_offer(),
                        Some(Offer::Update { allowed: true, .. })
                    )
            })
            .map(|listed| listed.machine.key)
            .collect();
        let title = if running > 0 {
            tr!("Updating {count} machines", count = running)
        } else if failed > 0 {
            tr!("Could not update {count} machines", count = failed)
        } else {
            tr!(
                "Update available for {count} machines",
                count = machines.len()
            )
        };
        let description = if by_hand > 0 {
            tr!("{manual} need a manual update", manual = by_hand)
        } else {
            String::new()
        };

        let action = (running == 0 && !targets.is_empty()).then(|| {
            let label: SharedString = if failed > 0 {
                meaning(0x51b6_4611_a869_9826, "Retry").into()
            } else if targets.len() == machines.len() {
                t("Update all").into()
            } else {
                tr!("Update {count} machines", count = targets.len()).into()
            };
            let targets = targets.clone();
            notice_button("update-machines", label, theme).on_click(cx.listener(
                move |this, _, _, cx| {
                    let targets = targets.clone();
                    this.session
                        .update(cx, |session, cx| update(session, targets, false, cx));
                },
            ))
        });
        let dismiss = (running == 0).then(|| {
            let shown: Vec<ServerKey> = machines.iter().map(|listed| listed.machine.key).collect();
            notice_dismiss("dismiss-updates", t("Dismiss update notice"), theme)
                .on_click(cx.listener(move |this, _, _, cx| this.dismiss_updates(&shown, cx)))
        });

        let glyph = if running == 0 && failed > 0 {
            "circle-alert"
        } else {
            "download"
        };
        let actions = div().flex().flex_none().children(action).children(dismiss);
        let details = self.update_details.then(|| {
            let popup = crate::menu::popover(theme)
                .id("update-machines-list")
                .w(dp(320.))
                .p_4()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.update_details = false;
                    cx.notify();
                }));
            let rows = machines.iter().map(|listed| listed.row(theme));
            deferred(
                div().absolute().bottom(dp(28.)).left_0().child(
                    popup.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .whitespace_normal()
                            .text_xs()
                            .line_height(dp(16.))
                            .children(rows),
                    ),
                ),
            )
            .with_priority(1)
        });
        let name = div()
            .id("update-machines-title")
            .relative()
            .cursor_pointer()
            .hover(|style| style.underline())
            .tip(tr!("{title}. View machines", title))
            .on_click(cx.listener(|this, _, _, cx| {
                this.update_details = !this.update_details;
                cx.notify();
            }))
            .child(SharedString::from(title));
        let name = div().relative().child(name).children(details);
        let row = super::notice_row_of(glyph, name, description, actions, theme);
        let tint = if failed > 0 {
            Tint::of(theme.destructive, 0.32, theme)
        } else {
            Tint::none(theme)
        };
        Some((row, tint))
    }

    fn dismiss_updates(&mut self, keys: &[ServerKey], cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let mut list = store::client_read(DISMISSED, cx);
        let known = list.as_array_mut().map(std::mem::take).unwrap_or_default();
        let new = keys
            .iter()
            .filter_map(|key| dismissal(session.machine(*key)));
        let mut all = known;
        for key in new {
            if !all.contains(&json!(key)) {
                all.push(json!(key));
            }
        }
        store::set_client(vec![(DISMISSED.to_owned(), json!(all))], cx);
        self.session.update(cx, |session, cx| {
            for key in keys {
                session.dismiss_update_failure(*key, cx);
            }
        });
        self.update_details = false;
        cx.notify();
    }
}

impl Listed<'_> {
    fn row(&self, theme: &Theme) -> impl IntoElement {
        let muted = |text: String| div().text_color(theme.muted_foreground).child(text);
        let state = match self.update {
            Some(Update::Running(stage)) => muted(stage.label().to_owned()),
            Some(Update::Failed { message, .. }) => div()
                .text_color(theme.error_foreground)
                .child(message.clone()),
            None if !self.updates_itself => muted(t("Manual update required").to_owned()),
            None if self.machine.is_connected() => muted(tr!(
                "Ready to update to {version}",
                version = env!("CARGO_PKG_VERSION")
            )),
            None => muted(t("Reconnect this machine to update").to_owned()),
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .child(self.machine.saved.label.clone()),
            )
            .child(state)
    }
}
