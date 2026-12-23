//! `SettingInheritance`: the mark beside a machine setting's title, orange while the machines in
//! scope differ, and the popover that says where each machine's value comes from.

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, deferred, div, px,
};
use serde_json::Value;
use t3_client::t3_protocol::shell::ServerKey;

use super::{SettingsView, store, widgets};
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

/// The row a mark waits for the pointer on.
pub const ROW_GROUP: &str = "settings-row";

/// `formatValue`.
fn shown(key: &str, value: &Value) -> String {
    let word = |text: &str| text.to_owned();
    match value {
        Value::Null => word(match key {
            "pullRequestMergeMethod" => t("Last selected"),
            "sidebarAutoSettleAfterDays" => t("Never"),
            "defaultModelSelection" => crate::i18n::meaning(0x7649_181b_d217_3f19, "Automatic"),
            "sourceControlWriterModelSelection" => t("Text generation model"),
            "reviewGuideModelSelection" => t("Source control writer model"),
            "defaultThreadEnvMode" | "worktreeSubmodules" => t("Inherit"),
            _ => t("Not set"),
        }),
        Value::Bool(on) => word(if *on {
            t("On")
        } else {
            crate::i18n::meaning(0x3b24_0ec4_e6df_5717, "Off")
        }),
        Value::Number(count) if key == "sidebarAutoSettleAfterDays" => match count.as_u64() {
            Some(1) => word("1 day"),
            _ => tr!("{count} days", count),
        },
        Value::Number(count) => count.to_string(),
        Value::String(text) => match (key, text.as_str()) {
            (_, "") => word(t("Empty")),
            ("defaultThreadEnvMode", "local") => word(t("Current checkout")),
            ("defaultThreadEnvMode", "worktree") => word(t("New worktree")),
            ("worktreeSubmodules", "recursive") => word(t("Recursive")),
            ("worktreeSubmodules", "top-level") => word(t("Top level only")),
            ("worktreeSubmodules", "none") => word(t("Skip")),
            ("pullRequestMergeMethod", "merge") => word(t("Merge")),
            ("pullRequestMergeMethod", "squash") => word(t("Squash and merge")),
            ("pullRequestMergeMethod", "rebase") => word(t("Rebase and merge")),
            ("pullRequestMergeMethod", "fast-forward") => word(t("Fast-forward merge")),
            _ => text.clone(),
        },
        Value::Array(items) => match items.len() {
            1 => word("1 item"),
            count => tr!("{count} items", count),
        },
        Value::Object(fields) => {
            let text = |name: &str| fields.get(name).and_then(Value::as_str);
            match (key, text("profile"), text("model"), text("mode")) {
                ("backgroundActivity", Some(profile), ..) => word(match profile {
                    "balanced" => t("Balanced"),
                    "performance" => t("Performance"),
                    "battery-saver" => t("Battery saver"),
                    "custom" => t("Advanced"),
                    other => other,
                }),
                (_, _, Some(model), _) => word(model),
                (_, _, _, Some(mode)) => word(match (key, mode) {
                    ("worktreeCleanup" | "agentFeedback", "off") => {
                        crate::i18n::meaning(0x3b24_0ec4_e6df_5717, "Off")
                    }
                    ("worktreeCleanup", _) => crate::i18n::meaning(0xd750_09ff_8e9d_41d5, "Custom"),
                    ("agentFeedback", "on-request") => t("When I ask"),
                    ("agentFeedback", "auto") => {
                        crate::i18n::meaning(0x7649_181b_d217_3f19, "Automatic")
                    }
                    ("sourceControlWritingStyle", "repo_conventions") => {
                        t("Repository conventions")
                    }
                    ("sourceControlWritingStyle", "conventional_commits") => {
                        t("Conventional Commits")
                    }
                    ("sourceControlWritingStyle", "custom") => t("Custom instructions"),
                    (_, other) => other,
                }),
                _ => word(crate::i18n::meaning(0xd750_09ff_8e9d_41d5, "Custom")),
            }
        }
    }
}

impl SettingsView {
    /// A machine's own value for a setting, or the default while it has none.
    pub(super) fn value_on(&self, machine: ServerKey, key: &str, cx: &gpui_kit::App) -> Value {
        match &self.host.read(cx).machine(machine).server_settings[key] {
            Value::Null => store::default_of(key),
            value => value.clone(),
        }
    }

    /// The mark, for a setting the machines keep. One set right here explains nothing new, so it
    /// waits for the pointer.
    pub fn value_source(
        &self,
        id: &str,
        key: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let targets = self.targets(cx);
        if store::is_client_key(key) || targets.is_empty() {
            return None;
        }
        let default = store::default_of(key);
        let mixed = self.mixed(key, cx);
        let customized = targets
            .iter()
            .any(|target| self.value_on(*target, key, cx) != default);
        let summary = if mixed {
            t("Mixed across selected environments")
        } else if customized {
            t("Set on the environment")
        } else {
            t("Built-in default")
        };
        let menu = SharedString::from(format!("{id}-source"));
        let open = self.open_menu.as_ref() == Some(&menu);
        let ink = if mixed {
            theme.warning
        } else {
            theme.muted_foreground
        };
        let hover = theme.accent;
        let mark = div()
            .id(menu.clone())
            .map(|mark| widgets::tabbed(mark, theme))
            .flex()
            .size(dp(20.))
            .items_center()
            .justify_center()
            .rounded(dp(6.))
            .cursor_pointer()
            .when(open, |mark| mark.bg(hover))
            .hover(move |style| style.bg(hover))
            .child(icon("layers", dp(12.), ink))
            .when(!open, |mark| mark.tip(summary))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_menu(menu.clone(), cx);
            }));
        let sources = open.then(|| {
            deferred(
                div().absolute().top(dp(24.)).left_0().child(
                    crate::menu::popover(theme)
                        .id(SharedString::from(format!("{id}-sources")))
                        .w(dp(320.))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                        .children(self.sources(id, key, targets, theme, cx)),
                ),
            )
            .with_priority(1)
        });
        Some(
            div()
                .relative()
                .flex_none()
                .when(!mixed && !open, |mark| {
                    mark.opacity(0.)
                        .group_hover(ROW_GROUP, |style| style.opacity(1.))
                })
                .child(mark)
                .children(sources)
                .into_any_element(),
        )
    }

    /// The machines by the value they have, the one the page reads from first.
    fn sources(
        &self,
        id: &str,
        key: &str,
        mut targets: Vec<ServerKey>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let first = self.session.read(cx).key;
        targets.sort_by_key(|target| *target != first);
        let several = targets.len() > 1;
        let mut groups: Vec<(Value, Vec<ServerKey>)> = Vec::new();
        for target in targets {
            let value = self.value_on(target, key, cx);
            match groups.iter_mut().find(|(known, _)| *known == value) {
                Some((_, members)) => members.push(target),
                None => groups.push((value, vec![target])),
            }
        }
        let default = store::default_of(key);
        let muted = theme.muted_foreground;
        let folds = groups.len() > 1;
        let divider = widgets::fade(theme.border, 0.6);
        let machines = |members: &[ServerKey], size: f32, cx: &Context<Self>| {
            let host = self.host.read(cx);
            let lines = members.iter().map(|member| {
                let machine = host.machine(*member);
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(size / 3.))
                    .child(icon(machine.icon(), px(size), muted))
                    .child(div().truncate().child(host.distinct_label(machine)))
            });
            lines.collect::<Vec<_>>()
        };
        let sections = groups
            .into_iter()
            .enumerate()
            .map(|(index, (value, members))| {
                let set = value != default;
                let layers = || {
                    let own = if set {
                        shown(key, &value)
                    } else {
                        t("Inherits").to_owned()
                    };
                    div()
                        .child(layer(t("Environment"), own, set, set, theme))
                        .child(layer(
                            crate::i18n::meaning(0x32cf_7644_d9c2_ba41, "Default"),
                            shown(key, &default),
                            !set,
                            true,
                            theme,
                        ))
                };
                let section = div().px_3().py(dp(10.)).when(index > 0, |section| {
                    section.border_t_1().border_color(divider)
                });
                if !several {
                    let name = machines(&members, 14., cx).into_iter().map(|name| {
                        name.pb(dp(6.))
                            .text_xs()
                            .line_height(dp(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted)
                    });
                    return section.children(name).child(layers());
                }
                if !folds {
                    return section.child(layers()).child(
                        div()
                            .px_2()
                            .pt(dp(6.))
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(muted)
                            .child(t("Same on all machines")),
                    );
                }
                let fold = format!("{id}-source-{index}");
                let unfolded = self.unfolded.contains(&fold);
                let hover = theme.accent;
                let trigger = div()
                    .id(SharedString::from(fold.clone()))
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .px(dp(10.))
                    .py(dp(4.))
                    .rounded(dp(8.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(&fold, cx)))
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .font_weight(FontWeight::MEDIUM)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .text_color(theme.foreground)
                                    .child(shown(key, &value)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .text_color(muted)
                                    .child(if set {
                                        t("Environment")
                                    } else {
                                        crate::i18n::meaning(0x32cf_7644_d9c2_ba41, "Default")
                                    }),
                            )
                            .child(icon(
                                if unfolded {
                                    "chevron-down"
                                } else {
                                    "chevron-right"
                                },
                                dp(12.),
                                muted,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(dp(2.))
                            .text_xs()
                            .line_height(dp(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted)
                            .children(machines(&members, 12., cx)),
                    );
                section
                    .child(trigger)
                    .when(unfolded, |section| section.child(layers().pt(dp(6.))))
            });
        sections.map(IntoElement::into_any_element).collect()
    }
}

/// One place a value can come from; `wins` marks the one it does.
fn layer(name: &'static str, value: String, wins: bool, set: bool, theme: &Theme) -> AnyElement {
    let muted = theme.muted_foreground;
    let ink = match (wins, set) {
        (true, _) => theme.foreground,
        (_, true) => muted,
        _ => widgets::fade(muted, 0.6),
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .px_2()
        .py_1()
        .rounded(dp(6.))
        .text_sm()
        .line_height(dp(20.))
        .when(wins, |row| row.bg(widgets::fade(theme.foreground, 0.06)))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(if wins { theme.foreground } else { muted })
                .when(wins, |name| name.font_weight(FontWeight::MEDIUM))
                .child(name),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(dp(6.))
                .text_color(ink)
                .child(div().max_w(dp(128.)).truncate().child(value))
                .child(div().size(dp(14.)).when(wins, |mark| {
                    mark.child(icon("check", dp(14.), theme.primary))
                })),
        )
        .into_any_element()
}
