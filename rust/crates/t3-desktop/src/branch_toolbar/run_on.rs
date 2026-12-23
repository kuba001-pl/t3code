//! `BranchToolbarEnvironmentSelector`: the machine a new thread starts on, for a project that is
//! on several, and the machine a started thread runs on.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Div, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, deferred,
    div,
};
use t3_client::t3_protocol::common::ProjectId;
use t3_client::t3_protocol::shell::ServerKey;

use super::BranchToolbar;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{RequestAddToMachine, Selection, Session};
use crate::theme::Theme;
use crate::ui::Tipped as _;
use crate::ui::{icon, middle_truncate, popup};

/// A machine and the project the draft would move to there.
type Choice = (ServerKey, Option<ProjectId>);

#[derive(Default)]
pub struct RunOn {
    /// The machines listed while the menu is open: pinning one keeps the rows in place.
    open: Option<Vec<Choice>>,
    /// Begins the menu with "Auto balance".
    balances: bool,
    /// Ends the menu with "Add to another machine".
    adds: bool,
    highlight: Option<usize>,
}

impl RunOn {
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    pub fn close(&mut self) {
        self.open = None;
    }

    /// How many rows stand above the machines.
    fn lead(&self) -> usize {
        usize::from(self.balances)
    }
}

impl BranchToolbar {
    /// The machines the open draft can run on.
    pub fn machines(&self, cx: &App) -> Vec<Choice> {
        let session = self.session.read(cx);
        let Selection::Draft { project, .. } = &session.selection else {
            return Vec::new();
        };
        if !session.has_several_machines() {
            return Vec::new();
        }
        let mut projects = session.shell.projects.iter();
        projects
            .find(|candidate| candidate.id == *project)
            .map_or_else(Vec::new, |project| {
                crate::project_groups::on_machines(session, project, cx)
            })
    }

    /// The open draft's project and the machines it can be added to, when there are any.
    pub fn addable(&self, cx: &App) -> Option<(ProjectId, Vec<ServerKey>)> {
        let session = self.session.read(cx);
        let Selection::Draft { project, .. } = &session.selection else {
            return None;
        };
        let mut projects = session.shell.projects.iter();
        let project = projects.find(|candidate| candidate.id == *project)?;
        let targets = crate::add_to_machine::targets(session, project, cx);
        (!targets.is_empty()).then(|| (project.id.clone(), targets))
    }

    /// The machine's name in the strip, and whether another can be picked. A started thread, or
    /// a project on one machine, names it only when it is not this computer
    /// (`shouldShowEnvironmentIndicator`).
    pub(super) fn run_on_label(&self, cx: &App) -> Option<(SharedString, &'static str, bool)> {
        let session = self.session.read(cx);
        let picks = self.machines(cx).len() > 1 || self.addable(cx).is_some();
        let shown =
            picks || (session.has_several_machines() && session.key != session.primary().key);
        if let Some(label) = session.balance_label(cx) {
            return Some((label.into(), "scale", true));
        }
        shown.then(|| (session.saved.label.clone().into(), session.icon(), picks))
    }

    /// Opens or closes the menu (`composer.host`).
    pub fn toggle_run_on(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.run_on.is_open() {
            self.run_on.close();
        } else {
            let choices = self.machines(cx);
            let adds = self.addable(cx).is_some();
            if choices.len() < 2 && !adds {
                return;
            }
            self.run_on.adds = adds;
            self.close_menus(cx);
            let session = self.session.read(cx);
            let current = session.key;
            self.run_on.balances = session.offers_balance(cx);
            self.run_on.highlight = if session.balance_label(cx).is_some() {
                Some(0)
            } else {
                let at = choices.iter().position(|(key, _)| *key == current);
                at.map(|at| at + self.run_on.lead())
            };
            self.run_on.open = Some(choices);
            window.focus(&self.menu_focus, cx);
        }
        cx.notify();
    }

    pub fn toggle_machine_pin(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| {
            session.edit_machine(key, cx, |saved| saved.pinned = !saved.pinned);
        });
    }

    fn pick_machine(&mut self, index: usize, cx: &mut Context<Self>) {
        let choices = self.run_on.open.take().unwrap_or_default();
        cx.notify();
        let lead = self.run_on.lead();
        if index < lead {
            self.session.update(cx, Session::balance_draft);
        } else if let Some(choice) = choices.into_iter().nth(index - lead) {
            self.run_on(choice, cx);
        } else if let Some((project, _)) = self.addable(cx) {
            self.session.update(cx, |_, cx| {
                cx.emit(RequestAddToMachine {
                    project,
                    target: None,
                });
            });
        }
    }

    /// Moves the open draft to that machine.
    pub fn run_on(&mut self, (key, project): Choice, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| {
            session.placed_by_hand(cx);
            if key != session.key {
                session.move_draft_to(key, project, cx);
            }
        });
    }

    fn on_run_on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let machines = self.run_on.open.as_ref().map_or(0, Vec::len);
        let count = self.run_on.lead() + machines + usize::from(self.run_on.adds);
        let at = self.run_on.highlight.unwrap_or(0);
        match event.keystroke.key.as_str() {
            "down" => self.run_on.highlight = Some((at + 1) % count.max(1)),
            "up" => self.run_on.highlight = Some((at + count.max(1) - 1) % count.max(1)),
            "enter" | "space" => return self.pick_machine(at, cx),
            "escape" => self.run_on.close(),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn machine_row(
        &self,
        index: usize,
        key: ServerKey,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let session = self.session.read(cx);
        let machine = session.machine(key);
        let pinned = machine.saved.pinned;
        let selected = key == session.key && session.balance_label(cx).is_none();
        let highlighted = self.run_on.highlight == Some(index);
        let muted = theme.muted_foreground;
        let ink = theme.foreground;
        let group = SharedString::from(format!("run-on-{key}"));
        let name = machine.saved.label.as_str();
        let id = SharedString::from(format!("run-on-pin-{key}"));
        let pin = crate::ui::pin_button(id, group.clone(), name, pinned, highlighted, theme, cx)
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_machine_pin(key, cx);
            }));
        div()
            .id(group.clone())
            .group(group)
            .flex()
            .items_center()
            .gap(dp(6.))
            .h(dp(32.))
            .px_2()
            .rounded(dp(4.))
            .cursor_pointer()
            .text_sm()
            .text_color(ink)
            .when(selected, |row| row.bg(ink.opacity(0.08)))
            .when(highlighted, |row| row.bg(theme.accent))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.run_on.highlight = Some(index);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| this.pick_machine(index, cx)))
            .child(icon(machine.icon(), dp(12.), muted))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(machine.saved.label.clone()),
            )
            .child(pin)
    }

    fn balance_row(&self, theme: &Theme, cx: &mut Context<Self>) -> Stateful<Div> {
        let label = self.session.read(cx).balance_label(cx);
        let ink = theme.foreground;
        div()
            .id("run-on-auto")
            .flex()
            .items_center()
            .gap(dp(6.))
            .h(dp(28.))
            .px_2()
            .rounded(dp(4.))
            .cursor_pointer()
            .text_sm()
            .text_color(ink)
            .when(label.is_some(), |row| row.bg(ink.opacity(0.08)))
            .when(self.run_on.highlight == Some(0), |row| row.bg(theme.accent))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if *hovered {
                    this.run_on.highlight = Some(0);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(|this, _, _, cx| this.pick_machine(0, cx)))
            .child(icon("scale", dp(12.), theme.muted_foreground))
            .child(label.unwrap_or_else(|| t("Auto balance")))
    }

    fn run_on_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let choices = self.run_on.open.iter().flatten();
        let keys: Vec<ServerKey> = choices.map(|(key, _)| *key).collect();
        let host = self.session.read(cx);
        let pins: Vec<bool> = (keys.iter())
            .map(|key| host.machine(*key).saved.pinned)
            .collect();
        let mut rows = Vec::new();
        let lead = self.run_on.lead();
        if self.run_on.balances {
            rows.push(self.balance_row(theme, cx).into_any_element());
        }
        for (index, key) in keys.into_iter().enumerate() {
            if index > 0 && pins[index - 1] && !pins[index] {
                rows.push(crate::menu::separator(theme).into_any_element());
            }
            rows.push(
                self.machine_row(index + lead, key, theme, cx)
                    .into_any_element(),
            );
        }
        if self.run_on.adds {
            let index = lead + pins.len();
            let here = self.run_on.highlight == Some(index);
            let ink = theme.foreground.opacity(if here { 1. } else { 0.55 });
            rows.push(
                div()
                    .id("run-on-add")
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .h(dp(28.))
                    .px_2()
                    .rounded(dp(4.))
                    .cursor_pointer()
                    .text_sm()
                    .text_color(ink)
                    .when(here, |row| row.bg(theme.accent))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            this.run_on.highlight = Some(index);
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_machine(index, cx)))
                    .child(icon(
                        "plus",
                        dp(12.),
                        theme.muted_foreground.opacity(if here { 1. } else { 0.55 }),
                    ))
                    .child(t("Add to another machine"))
                    .into_any_element(),
            );
        }
        popup(theme)
            .id("run-on-menu")
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.on_run_on_key(event, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::PinThread, _, cx| {
                let choices = this.run_on.open.iter().flatten();
                let lead = this.run_on.lead();
                let at = this.run_on.highlight.and_then(|at| at.checked_sub(lead));
                if let Some(key) = at.and_then(|at| choices.map(|(key, _)| *key).nth(at)) {
                    this.toggle_machine_pin(key, cx);
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_trigger {
                    this.run_on.close();
                    cx.notify();
                }
            }))
            .p_1()
            .child(
                div()
                    .px_2()
                    .py(dp(6.))
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(t("Run on")),
            )
            .children(rows)
            .into_any_element()
    }

    /// The strip's machine control: a menu, or only the name.
    pub(super) fn run_on_control(
        &self,
        compact: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (label, glyph, picks) = self.run_on_label(cx)?;
        if !picks || self.started(cx) {
            return Some(resting("run-on", glyph, label, None, compact, theme));
        }
        let open = self.run_on.is_open();
        let trigger = Self::control("run-on", glyph, label.clone(), open, compact, theme)
            .when(!open, |trigger| trigger.tip(label))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                this.over_trigger = *hovered;
                cx.notify();
            }))
            .on_click(cx.listener(|this, _, window, cx| this.toggle_run_on(window, cx)));
        let menu = open.then(|| {
            deferred(
                div()
                    .absolute()
                    .top(dp(28.))
                    .left_0()
                    .min_w(dp(160.))
                    .max_w(dp(320.))
                    .child(self.run_on_menu(theme, cx)),
            )
            .with_priority(1)
        });
        Some(
            div()
                .relative()
                .flex_none()
                .child(trigger)
                .children(menu)
                .into_any_element(),
        )
    }
}

/// A control of the strip that only tells: a started thread keeps its machine and its folder.
pub(super) fn resting(
    id: &'static str,
    glyph: &'static str,
    label: SharedString,
    tip: Option<SharedString>,
    compact: bool,
    theme: &Theme,
) -> AnyElement {
    let color = quiet(theme);
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(6.))
        .h(dp(24.))
        .px(dp(8.))
        .text_xs()
        .text_color(color)
        .child(icon(glyph, dp(12.), color))
        .when(!compact, |row| {
            row.child(
                div()
                    .flex()
                    .min_w_0()
                    .max_w(dp(240.))
                    .child(middle_truncate(label.clone())),
            )
        })
        .tip(tip.unwrap_or(label))
        .into_any_element()
}

/// `text-muted-foreground/70`.
fn quiet(theme: &Theme) -> gpui_kit::Hsla {
    crate::settings::widgets::fade(theme.muted_foreground, 0.7)
}
