//! `SettingInheritance`: the mark beside a machine setting's title, orange while the machines in
//! scope differ, and the popover that says where each machine's value comes from.

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, deferred, div, px,
};
use serde_json::{Value, json};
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
            crate::i18n::meaning(0x2cce_b4a0_925c_8b62, "On")
        } else {
            crate::i18n::meaning(0xa113_52ac_5219_9199, "Off")
        }),
        Value::Number(count) if key == "sidebarAutoSettleAfterDays" => {
            let count = count.as_u64().unwrap_or_default() as usize;
            crate::i18n::counted(count, "{n} day", "{n} days")
        }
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
        Value::Array(items) => crate::i18n::counted(items.len(), "{n} item", "{n} items"),
        Value::Object(fields) => {
            let text = |name: &str| fields.get(name).and_then(Value::as_str);
            match (key, text("profile"), text("model"), text("mode")) {
                ("backgroundActivity", Some(profile), ..) => word(match profile {
                    "balanced" => t("Balanced"),
                    "performance" => t("Performance"),
                    "battery-saver" => t("Battery saver"),
                    "custom" => crate::i18n::meaning(0xa418_60df_090d_a07d, "Advanced"),
                    other => other,
                }),
                (_, _, Some(model), _) => word(model),
                (_, _, _, Some(mode)) => word(match (key, mode) {
                    ("agentFeedback", "off") => t("Off"),
                    ("worktreeCleanup", "off") => {
                        crate::i18n::meaning(0xa113_52ac_5219_9199, "Off")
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

/// `PROJECT_FILE_BACKED_SETTINGS`: what a repository's `t3.json` may say, and what holds when
/// nobody says anything.
const FILE_BACKED: [(&str, &str); 2] = [
    ("defaultThreadEnvMode", "local"),
    ("worktreeSubmodules", "recursive"),
];

pub(super) fn built_in(key: &str) -> Option<&'static str> {
    let mut backed = FILE_BACKED.iter();
    backed
        .find(|(backed, _)| *backed == key)
        .map(|(_, built_in)| *built_in)
}

impl SettingsView {
    /// Reads the `t3.json` of each checkout the page is about, once.
    pub(super) fn read_project_files(&mut self, cx: &mut Context<Self>) {
        for (server, id) in self.project_scope(cx) {
            let at = (server, id);
            if self.project_files.contains_key(&at) {
                continue;
            }
            self.project_files.insert(at.clone(), Value::Null);
            let host = self.host.read(cx);
            let Some(root) = host.project_root(&at.1) else {
                continue;
            };
            let input = json!({"cwd": root, "relativePath": "t3.json"});
            let read = host.call_on(server, "projects.readFile", input);
            cx.spawn(async move |this, cx| {
                let file = read
                    .await
                    .ok()
                    .filter(|file| file["truncated"] != true)
                    .and_then(|file| serde_json::from_str(file["contents"].as_str()?).ok());
                if let Some(file) = file {
                    let _ = this.update(cx, |this, cx| {
                        this.project_files.insert(at, file);
                        cx.notify();
                    });
                }
            })
            .detach();
        }
    }

    /// What the checkout's `t3.json` says about a setting that neither the project nor its
    /// machine set.
    fn of_file(&self, machine: ServerKey, key: &str, cx: &gpui_kit::App) -> Option<Value> {
        built_in(key)?;
        if !self.host.read(cx).machine(machine).server_settings[key].is_null() {
            return None;
        }
        let mut scope = self.project_scope(cx).into_iter();
        let checkout = scope.find(|(server, _)| *server == machine)?;
        let value = &self.project_files.get(&checkout)?[key];
        value.is_string().then(|| value.clone())
    }

    /// A machine's own value for a setting, or the default while it has none.
    pub(super) fn value_on(&self, machine: ServerKey, key: &str, cx: &gpui_kit::App) -> Value {
        if let Some(own) = self.projects_own(machine, key, cx) {
            return own;
        }
        if let Some(of_file) = self.of_file(machine, key, cx) {
            return of_file;
        }
        match &self.host.read(cx).machine(machine).server_settings[key] {
            Value::Null => store::default_of(key),
            value => value.clone(),
        }
    }

    /// What the project the page is about inherits for a setting.
    pub(super) fn machines_value(&self, key: &str, cx: &gpui_kit::App) -> Value {
        let server = self.project_scope(cx).first().map(|(server, _)| *server);
        let server = server.unwrap_or_else(|| self.session.read(cx).key);
        match &self.host.read(cx).machine(server).server_settings[key] {
            Value::Null => store::default_of(key),
            value => value.clone(),
        }
    }

    /// What the project the page is about sets for itself on a machine, if anything.
    pub(super) fn projects_own(
        &self,
        machine: ServerKey,
        key: &str,
        cx: &gpui_kit::App,
    ) -> Option<Value> {
        let settings = &self.host.read(cx).machine(machine).server_settings;
        let overrides = &settings["projectSettingsOverrides"];
        let scope = self.project_scope(cx).into_iter();
        let mut here = scope.filter(|(server, _)| *server == machine);
        here.find_map(|(_, id)| overrides[id].get(key).cloned())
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
        // What no project can override says nothing about one.
        let project = !self.project_scope(cx).is_empty() && super::is_project_key(key);
        let own =
            project && (targets.iter()).any(|target| self.projects_own(*target, key, cx).is_some());
        let inherited;
        let summary = if mixed {
            t("Mixed across selected environments")
        } else if own {
            t("Overridden for this project")
        } else if (targets.iter()).any(|target| self.of_file(*target, key, cx).is_some()) {
            t("Inherited from the repository's t3.json")
        } else if project {
            let host = self.host.read(cx);
            match targets.as_slice() {
                [one] => {
                    let environment = host.machine(*one).environment_label();
                    inherited = tr!("Inherited from {environment}", environment);
                    &inherited
                }
                _ => t("Inherited from environment"),
            }
        } else if customized {
            t("Set on the environment")
        } else {
            t("Built-in default")
        };
        let menu = SharedString::from(format!("{id}-source"));
        let open = self.open_menu.as_ref() == Some(&menu);
        let summary = summary.to_owned();
        let ink = if mixed {
            theme.warning
        } else if own {
            theme.primary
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
                .when(!mixed && !open && !project, |mark| {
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
            let own = self.projects_own(target, key, cx);
            let same = |member: ServerKey| self.projects_own(member, key, cx) == own;
            match (groups.iter_mut()).find(|(known, members)| *known == value && same(members[0])) {
                Some((_, members)) => members.push(target),
                None => groups.push((value, vec![target])),
            }
        }
        let project = !self.project_scope(cx).is_empty();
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
                let own = self.projects_own(members[0], key, cx);
                let machine = match &self.host.read(cx).machine(members[0]).server_settings[key] {
                    Value::Null => default.clone(),
                    value => value.clone(),
                };
                let set = machine != default;
                let of_file = self.of_file(members[0], key, cx).filter(|_| own.is_none());
                let backed = built_in(key).filter(|_| project);
                let layers = || {
                    let project = project.then(|| {
                        let text = match &own {
                            Some(own) => shown(key, own),
                            None => t("Inherits").to_owned(),
                        };
                        layer(t("Project"), text, own.is_some(), own.is_some(), theme)
                    });
                    let set_here = set && own.is_none();
                    let file = backed.map(|_| {
                        let text = match &of_file {
                            Some(value) => shown(key, value),
                            None => t("Inherits").to_owned(),
                        };
                        layer("t3.json", text, of_file.is_some(), of_file.is_some(), theme)
                    });
                    let machine_text = if set {
                        shown(key, &machine)
                    } else {
                        t("Inherits").to_owned()
                    };
                    div()
                        .children(project)
                        .child(layer(t("Environment"), machine_text, set_here, set, theme))
                        .children(file)
                        .child(layer(
                            crate::i18n::meaning(0x3c99_f657_0374_198e, "Default"),
                            match key {
                                "defaultThreadEnvMode" => t("Current checkout").to_owned(),
                                "worktreeSubmodules" => t("Recursive").to_owned(),
                                _ => shown(key, &default),
                            },
                            !set && own.is_none() && of_file.is_none(),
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
                                    .child(if own.is_some() {
                                        t("Project")
                                    } else if of_file.is_some() {
                                        "t3.json"
                                    } else if set {
                                        t("Environment")
                                    } else {
                                        crate::i18n::meaning(0x3c99_f657_0374_198e, "Default")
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
pub(super) fn layer(
    name: &'static str,
    value: String,
    wins: bool,
    set: bool,
    theme: &Theme,
) -> AnyElement {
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
