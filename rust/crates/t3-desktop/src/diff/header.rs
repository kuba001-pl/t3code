//! The diff panel's header row (`headerRow` in `DiffPanel.tsx`): the scope menu with its Turn and
//! Commits submenus, the base ref picker, the totals, and the view toggles.

use gpui_kit::AnimationExt as _;
use gpui_kit::Focusable as _;
use gpui_kit::component::input::Input;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, deferred, div, px,
};
use serde_json::{Value, json};

use super::{Choice, DiffPanel, GitKind, Menu, Resolved};
use crate::bridge;
use crate::i18n::t;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::theme::Theme;
use crate::ui::{Tipped, icon, popup};

/// `--contrast-accent` (a pressed ghost toggle) and `bg-input/40` (the segmented track).
pub fn pressed_bg(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        gpui_kit::white().opacity(0.04)
    } else {
        theme.accent
    }
}

pub fn segmented_track(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        gpui_kit::white().opacity(0.044)
    } else {
        theme.input.opacity(0.4)
    }
}

pub fn segmented_active(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        gpui_kit::white().opacity(0.078)
    } else {
        theme.background
    }
}

/// `Button size="xs"`: 24px, `px-[7px]` inside a 1px border, text-xs medium, a 14px chevron
/// pulled in 2px each side.
fn xs_button(
    id: &'static str,
    label: SharedString,
    secondary: bool,
    open: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    let (bg, fg) = if secondary {
        (
            Some(gpui_kit::white().opacity(if theme.is_dark() { 0.03 } else { 0. })),
            theme.foreground,
        )
    } else {
        (None, theme.muted_foreground)
    };
    let secondary_light: Hsla = gpui_kit::rgb(0xfa_fa_fa).into();
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(6.))
        .h(dp(24.))
        .min_w_0()
        .px(dp(8.))
        .rounded(dp(8.))
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .cursor_pointer()
        .map(|button| match (secondary, theme.is_dark()) {
            (true, true) => button.when_some(bg, Styled::bg),
            // `bg-secondary` (zinc-50).
            (true, false) => button.bg(secondary_light),
            _ => button,
        })
        .when(open, |button| button.bg(hover).text_color(theme.foreground))
        .hover(move |style| style.bg(hover))
        .child(div().min_w_0().truncate().child(label))
        .child(icon("chevron-down", dp(14.), fg).opacity(0.7).mx(dp(-2.)))
}

/// `Toggle variant="ghost" size="sm"` or `Button size="icon-sm" variant="ghost"`: 28px, a 14px icon.
fn tool(
    id: &'static str,
    glyph: &'static str,
    pressed: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    tool_colored(id, glyph, pressed, theme.foreground.opacity(0.8), theme)
}

/// `Button variant="ghost"`: its icon in `--contrast-muted-foreground`.
fn ghost_button(
    id: &'static str,
    glyph: &'static str,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    tool_colored(id, glyph, false, theme.muted_foreground, theme)
}

/// `RefreshIcon`: spins (`animate-spin`, 1s linear) only while a refresh is in flight, so an
/// idle panel schedules no frames.
fn refresh_button(refreshing: bool, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    let glyph = icon("refresh-cw", dp(14.), theme.muted_foreground);
    let hover = theme.accent;
    div()
        .id("diff-refresh")
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(dp(8.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .map(|button| {
            if refreshing {
                button.child(glyph.with_animation(
                    "diff-refresh-spin",
                    gpui_kit::Animation::new(std::time::Duration::from_secs(1)).repeat(),
                    |glyph, delta| {
                        glyph.with_transformation(gpui_kit::Transformation::rotate(
                            gpui_kit::percentage(delta),
                        ))
                    },
                ))
            } else {
                button.child(glyph)
            }
        })
}

fn tool_colored(
    id: &'static str,
    glyph: &'static str,
    pressed: bool,
    color: Hsla,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(dp(8.))
        .cursor_pointer()
        .when(pressed, |button| button.bg(pressed_bg(theme)))
        .hover(move |style| style.bg(hover))
        .child(icon(glyph, dp(14.), color))
}

/// `MenuRadioItem`: 28px, `px-2`, text-sm; the checked row tinted.
fn radio_item(
    id: impl Into<gpui_kit::ElementId>,
    checked: bool,
    highlighted: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .h(dp(28.))
        .px_2()
        .rounded(dp(4.))
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.foreground)
        .cursor_pointer()
        .when(checked, |row| row.bg(theme.foreground.opacity(0.08)))
        .when(highlighted, |row| row.bg(hover))
        .hover(move |style| style.bg(hover))
}

fn disabled_item(text: impl Into<SharedString>, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .min_h(dp(28.))
        .px_2()
        .py_1()
        .text_sm()
        .text_color(theme.foreground)
        .opacity(0.64)
        .child(text.into())
        .into_any_element()
}

/// `formatShortTimestamp`: `hour: numeric, minute: 2-digit` ("9:40", "9:40 AM").
fn short_time(iso: &str) -> String {
    let clock = crate::time::clock(iso);
    match clock.strip_prefix('0') {
        Some(rest) if rest.len() == 4 => rest.to_owned(),
        _ => clock,
    }
}

/// The scope trigger's label (`selectedScopeLabel`).
fn scope_label(panel: &DiffPanel, cx: &gpui_kit::App) -> SharedString {
    match panel.resolved(cx) {
        Resolved::Turn { latest: true, .. } => t("Latest turn").into(),
        Resolved::Turn { count, .. } => tr!("Turn {count}", count).into(),
        Resolved::Git {
            kind: GitKind::Commit,
            sha,
            ..
        } => {
            let sha = sha.unwrap_or_default();
            panel
                .source()
                .filter(|source| source.head_ref.as_deref() == Some(sha.as_str()))
                .and_then(|source| source.commit_subject.clone())
                .unwrap_or_else(|| crate::i18n::meaning(0x08ee_131f_304c_3cfa, "Commit").into())
                .into()
        }
        Resolved::Git {
            kind: GitKind::Unstaged,
            ..
        } => t("Uncommitted").into(),
        Resolved::Git { .. } => t("Changes").into(),
        Resolved::ToolCall(_) => t("Tool call").into(),
    }
}

impl DiffPanel {
    fn toggle_menu(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = if self.menu == Some(menu) {
            None
        } else {
            Some(menu)
        };
        self.menu_highlight = None;
        self.sub_highlight = None;
        match self.menu {
            Some(Menu::Scope) => {
                self.focus_menu = true;
                self.load_commits(cx);
            }
            Some(Menu::Base) => {
                self.refs = super::Refs::default();
                self.load_refs(cx);
            }
            _ => {}
        }
        cx.notify();
    }

    /// `review.getBranchCommits` for the Commits submenu.
    pub(super) fn load_commits(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let Some(cwd) = self.cwd(cx) else {
            return;
        };
        let mut payload = json!({ "cwd": cwd });
        if let Some(base) = self.thread_choice(cx).base {
            payload["baseRef"] = json!(base);
        }
        let request = bridge::spawn(async move {
            client
                .call::<Value>("review.getBranchCommits", payload)
                .await
        });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Some(Ok(value)) => {
                        this.commits.list = value["commits"]
                            .as_array()
                            .map(|commits| {
                                commits
                                    .iter()
                                    .filter_map(|commit| {
                                        Some((
                                            commit["sha"].as_str()?.to_owned(),
                                            commit["subject"]
                                                .as_str()
                                                .unwrap_or_default()
                                                .to_owned(),
                                            commit["committedAt"]
                                                .as_str()
                                                .unwrap_or_default()
                                                .to_owned(),
                                        ))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        this.commits.truncated = value["truncated"] == json!(true);
                        this.commits.error = None;
                    }
                    Some(Err(error)) => {
                        this.commits.error = Some(super::error_text(&error).to_string());
                    }
                    None => {}
                }
                this.commits.loaded = true;
                cx.notify();
                this.tasks.retain(|task| !task.is_ready());
            });
        }));
    }

    /// `vcs.listRefs` local and remote, filtered by the search (`baseRefChoices`).
    pub fn load_refs(&mut self, cx: &mut Context<Self>) {
        if self.menu != Some(Menu::Base) {
            return;
        }
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let cwd = self
            .loaded
            .as_ref()
            .map(|loaded| loaded.cwd.clone())
            .or_else(|| self.cwd(cx))
            .unwrap_or_default();
        let query = self.ref_query.read(cx).value().trim().to_owned();
        let payload = |kind: &str| {
            let mut payload = json!({
                "cwd": cwd,
                "includeMatchingRemoteRefs": true,
                "refKind": kind,
                "limit": 100,
            });
            if !query.is_empty() {
                payload["query"] = json!(query);
            }
            payload
        };
        let (local, remote) = (payload("local"), payload("remote"));
        let request = bridge::spawn(async move {
            let local = client.call::<Value>("vcs.listRefs", local).await;
            let remote = client.call::<Value>("vcs.listRefs", remote).await;
            (local, remote)
        });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |this, cx| {
                if let Some((local, remote)) = result {
                    let refs = |value: Result<Value, _>| {
                        value
                            .ok()
                            .and_then(|value| value["refs"].as_array().cloned())
                            .unwrap_or_default()
                    };
                    this.refs.local = refs(local);
                    this.refs.remote = refs(remote);
                    this.refs.loaded = true;
                }
                cx.notify();
                this.tasks.retain(|task| !task.is_ready());
            });
        }));
    }

    /// `buildBaseRefChoices`: (label, local name, remote name).
    fn base_choices(&self, head: &str) -> Vec<(String, Option<String>, Option<String>)> {
        let name = |value: &Value| value["name"].as_str().unwrap_or_default().to_owned();
        let remote_branch = |value: &Value| {
            let name = name(value);
            match value["remoteName"].as_str() {
                Some(remote) => name
                    .strip_prefix(&format!("{remote}/"))
                    .map(str::to_owned)
                    .unwrap_or(name),
                None => name,
            }
        };
        let mut unused: Vec<bool> = vec![true; self.refs.remote.len()];
        let mut choices = Vec::new();
        for local in self.refs.local.iter().filter(|local| name(local) != head) {
            let local_name = name(local);
            let matches: Vec<usize> = (0..self.refs.remote.len())
                .filter(|index| {
                    unused[*index] && remote_branch(&self.refs.remote[*index]) == local_name
                })
                .collect();
            let remote = matches
                .iter()
                .find(|index| self.refs.remote[**index]["remoteName"] == "origin")
                .or(matches.first())
                .copied();
            if let Some(index) = remote {
                unused[index] = false;
            }
            choices.push((
                local_name.clone(),
                Some(local_name),
                remote.map(|index| name(&self.refs.remote[index])),
            ));
        }
        for (index, remote) in self.refs.remote.iter().enumerate() {
            if unused[index] {
                choices.push((name(remote), None, Some(name(remote))));
            }
        }
        choices
    }

    /// The scope menu's rows: Changes, Uncommitted, Latest turn, then the submenus.
    fn scope_rows(&self) -> Vec<ScopeRow> {
        let mut rows = vec![
            ScopeRow::Pick(Choice::Branch),
            ScopeRow::Pick(Choice::Unstaged),
            ScopeRow::Pick(Choice::LatestTurn),
        ];
        if !self.turns().is_empty() {
            rows.push(ScopeRow::Sub(Menu::Turns));
        }
        rows.push(ScopeRow::Sub(Menu::Commits));
        rows
    }

    /// `Menu` keys: arrows move the highlight (wrapping), Enter picks or opens, ArrowRight opens
    /// a submenu on its first row, ArrowLeft returns to the parent row, Escape closes.
    fn on_menu_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let step = |at: Option<usize>, count: usize, down: bool| {
            (count > 0).then(|| match (at, down) {
                (None, true) => 0,
                (None, false) => count - 1,
                (Some(at), true) => (at + 1) % count,
                (Some(at), false) => (at + count - 1) % count,
            })
        };
        let rows = self.scope_rows();
        let key = event.keystroke.key.as_str();
        let in_sub =
            matches!(self.menu, Some(Menu::Turns | Menu::Commits)) && self.sub_highlight.is_some();
        if in_sub {
            let count = match self.menu {
                Some(Menu::Turns) => self.turns().len(),
                _ => self.commits.list.len(),
            };
            match key {
                "down" | "up" => {
                    self.sub_highlight = step(self.sub_highlight, count, key == "down");
                }
                "left" => self.sub_highlight = None,
                "enter" | "space" => {
                    let choice = match (self.menu, self.sub_highlight) {
                        (Some(Menu::Turns), Some(at)) => self
                            .turns()
                            .get(at)
                            .map(|turn| Choice::Turn(turn.run.clone())),
                        (_, Some(at)) => self
                            .commits
                            .list
                            .get(at)
                            .map(|(sha, ..)| Choice::Commit(sha.clone())),
                        _ => None,
                    };
                    if let Some(choice) = choice {
                        self.select(choice, cx);
                    }
                }
                "escape" => self.menu = None,
                _ => return,
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        match key {
            "down" | "up" => {
                // A submenu row opens on ArrowRight or Enter, not on arrival; moving closes one.
                self.menu_highlight = step(self.menu_highlight, rows.len(), key == "down");
                self.menu = Some(Menu::Scope);
            }
            "enter" | "space" | "right" => match self.menu_highlight.and_then(|at| rows.get(at)) {
                Some(ScopeRow::Pick(choice)) if key != "right" => self.select(choice.clone(), cx),
                Some(ScopeRow::Sub(menu)) => {
                    self.menu = Some(*menu);
                    self.sub_highlight = Some(0);
                }
                _ => return,
            },
            "left" if matches!(self.menu, Some(Menu::Turns | Menu::Commits)) => {
                self.menu = Some(Menu::Scope);
            }
            "escape" => self.menu = None,
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
}

enum ScopeRow {
    Pick(Choice),
    Sub(Menu),
}

fn scope_menu(
    panel: &DiffPanel,
    theme: &Theme,
    window: &Window,
    cx: &mut Context<DiffPanel>,
) -> AnyElement {
    let resolved = panel.resolved(cx);
    let value = match (&resolved, panel.choice(cx)) {
        (Resolved::Turn { latest: true, .. }, _) => "latest",
        (Resolved::Turn { .. } | Resolved::ToolCall(_), _) => "",
        (_, Choice::Unstaged) => "unstaged",
        (_, Choice::Commit(_)) => "",
        _ => "branch",
    };
    let highlight = |row: usize| panel.menu_highlight == Some(row);
    let item = |id: &'static str,
                label: &'static str,
                row: usize,
                choice: Choice,
                cx: &mut Context<DiffPanel>| {
        radio_item(id, value == id, highlight(row), theme)
            .child(div().flex_1().child(label))
            .on_click(cx.listener(move |this, _, _, cx| this.select(choice.clone(), cx)))
    };
    let sub = |id: &'static str,
               label: &'static str,
               row: usize,
               menu: Menu,
               cx: &mut Context<DiffPanel>| {
        let open = panel.menu == Some(menu);
        radio_item(id, false, open || highlight(row), theme)
            .child(div().flex_1().child(label))
            .child(icon("chevron-right", dp(16.), theme.muted_foreground).opacity(0.8))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered && this.menu != Some(menu) {
                    this.menu = Some(menu);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.menu = Some(menu);
                cx.notify();
            }))
    };
    let mut menu = popup(theme)
        .id("diff-scope-menu")
        .min_w(dp(160.))
        .p_1()
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            if !this.over_trigger {
                this.menu = None;
                cx.notify();
            }
        }))
        .child(
            item("branch", t("Changes"), 0, Choice::Branch, cx).on_hover(cx.listener(
                |this, hovered: &bool, _, cx| {
                    if *hovered && this.menu != Some(Menu::Scope) {
                        this.menu = Some(Menu::Scope);
                        cx.notify();
                    }
                },
            )),
        )
        .child(item("unstaged", t("Uncommitted"), 1, Choice::Unstaged, cx))
        .child(item("latest", t("Latest turn"), 2, Choice::LatestTurn, cx));
    if !panel.turns().is_empty() {
        menu = menu.child(sub("turn-sub", t("Turn"), 3, Menu::Turns, cx));
    }
    let commits_row = if panel.turns().is_empty() { 3 } else { 4 };
    menu = menu.child(sub(
        "commits-sub",
        t("Commits"),
        commits_row,
        Menu::Commits,
        cx,
    ));
    let submenu: Option<AnyElement> = match panel.menu {
        Some(Menu::Turns) => {
            let selected = match &resolved {
                Resolved::Turn { run, .. } => Some(run.clone()),
                Resolved::Git { .. } | Resolved::ToolCall(_) => None,
            };
            let rows: Vec<AnyElement> = panel
                .turns()
                .iter()
                .enumerate()
                .map(|(index, turn)| {
                    let run = turn.run.clone();
                    radio_item(
                        ("turn", index),
                        selected.as_deref() == Some(turn.run.as_str()),
                        panel.sub_highlight == Some(index),
                        theme,
                    )
                    .child(div().child(tr!("Turn {count}", count = turn.count)))
                    .child(
                        div()
                            .ml_auto()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(short_time(&turn.completed)),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select(Choice::Turn(run.clone()), cx);
                    }))
                    .into_any_element()
                })
                .collect();
            Some(
                popup(theme)
                    .id("diff-turns")
                    .min_w(dp(160.))
                    .p_1()
                    .children(rows)
                    .into_any_element(),
            )
        }
        Some(Menu::Commits) => {
            let selected = match &resolved {
                Resolved::Git {
                    kind: GitKind::Commit,
                    sha,
                    ..
                } => sha.clone(),
                _ => None,
            };
            let now = crate::time::now();
            let rows: Vec<AnyElement> = panel
                .commits
                .list
                .iter()
                .enumerate()
                .map(|(index, (sha, subject, at))| {
                    let choice = Choice::Commit(sha.clone());
                    radio_item(
                        ("commit", index),
                        selected.as_deref() == Some(sha.as_str()),
                        panel.sub_highlight == Some(index),
                        theme,
                    )
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_3()
                            .child(div().flex_1().min_w_0().truncate().child(subject.clone()))
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(crate::time::relative_ago(at, now)),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px_2()
                            .font_family(mono_font())
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(sha.chars().take(7).collect::<String>()),
                    )
                    .tip(subject.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.select(choice.clone(), cx)))
                    .into_any_element()
                })
                .collect();
            let status = if let Some(error) = &panel.commits.error {
                Some(disabled_item(error.clone(), theme))
            } else if !panel.commits.loaded {
                Some(disabled_item(t("Loading commits..."), theme))
            } else if panel.commits.list.is_empty() {
                Some(disabled_item(t("No commits on this branch."), theme))
            } else if panel.commits.truncated {
                Some(disabled_item(
                    tr!(
                        "Showing latest {count} commits",
                        count = panel.commits.list.len()
                    ),
                    theme,
                ))
            } else {
                None
            };
            Some(
                popup(theme)
                    .id("diff-commits")
                    .w(dp(384.))
                    .max_h(dp(320.))
                    .p_1()
                    .overflow_y_scroll()
                    .children(rows)
                    .children(status)
                    .into_any_element(),
            )
        }
        _ => None,
    };
    let turns_offset = if panel.turns().is_empty() { 0. } else { 28. };
    div()
        .relative()
        .child(menu)
        .children(submenu.map(|submenu| {
            // Beside its row, aligned to it: on the right when it fits in the window (with the
            // popup's 8px collision padding), else flipped to the left, as the web's does.
            let top = match panel.menu {
                Some(Menu::Turns) => 84.,
                _ => 84. + turns_offset,
            };
            let width = if panel.menu == Some(Menu::Commits) {
                384.
            } else {
                160.
            };
            let room = f32::from(window.viewport_size().width) - panel.scope_left.get() - 156.;
            let right = room >= width + 8.;
            div()
                .absolute()
                .top(px(top))
                .when(!right, |anchor| anchor.right(dp(156.)))
                .when(right, |anchor| anchor.left(dp(156.)))
                .child(submenu)
        }))
        .into_any_element()
}

fn base_picker(
    panel: &DiffPanel,
    head: &str,
    selected: Option<&str>,
    theme: &Theme,
    window: &Window,
    cx: &mut Context<DiffPanel>,
) -> AnyElement {
    let query = panel.ref_query.read(cx).value().trim().to_lowercase();
    let choices: Vec<_> = panel
        .base_choices(head)
        .into_iter()
        .filter(|(label, local, remote)| {
            query.is_empty()
                || [Some(label), local.as_ref(), remote.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|name| name.to_lowercase().contains(&query))
        })
        .collect();
    let underline = if panel.ref_query.read(cx).focus_handle(cx).is_focused(window) {
        theme.primary
    } else {
        theme.border.opacity(0.7)
    };
    let hover = theme.accent;
    let mut rows: Vec<AnyElement> = Vec::new();
    if query.is_empty() {
        rows.push(
            div()
                .id("base-automatic")
                .flex()
                .items_center()
                .h(dp(28.))
                .px_2()
                .rounded(dp(4.))
                .text_sm()
                .cursor_pointer()
                .when(selected.is_none(), |row| row.bg(theme.accent))
                .hover(move |style| style.bg(hover))
                .child(crate::i18n::meaning(0x7dab_178e_a684_3399, "Automatic"))
                .on_click(cx.listener(|this, _, _, cx| this.select_base(None, cx)))
                .into_any_element(),
        );
    }
    for (index, (label, local, remote)) in choices.into_iter().enumerate() {
        let use_remote = remote.is_some() && selected == remote.as_deref();
        let value = if use_remote {
            remote.clone()
        } else {
            local.clone().or_else(|| remote.clone())
        };
        let is_selected = selected.is_some() && selected == value.as_deref();
        let both = local.is_some() && remote.is_some();
        let trailing: AnyElement = if both {
            let (local, remote) = (local.clone(), remote.clone());
            crate::settings::widgets::switch(("base-remote", index), use_remote, false, theme)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    let next = if use_remote {
                        local.clone()
                    } else {
                        remote.clone()
                    };
                    if next.is_some() {
                        this.select_base(next, cx);
                    }
                }))
                .into_any_element()
        } else if remote.is_some() {
            div()
                .id(("remote-only", index))
                .flex()
                .justify_end()
                .child(icon("check", dp(12.), theme.muted_foreground))
                .tip(t("Remote only"))
                .into_any_element()
        } else {
            div().into_any_element()
        };
        rows.push(
            div()
                .id(("base", index))
                .flex()
                .items_center()
                .h(dp(28.))
                .px_2()
                .rounded(dp(4.))
                .text_sm()
                .cursor_pointer()
                .when(is_selected, |row| row.bg(theme.accent))
                .hover(move |style| style.bg(hover))
                .child(div().flex_1().min_w_0().truncate().pr_2().child(label))
                .child(div().w(dp(32.)).flex().justify_end().child(trailing))
                .on_click(cx.listener(move |this, _, _, cx| this.select_base(value.clone(), cx)))
                .into_any_element(),
        );
    }
    let empty = rows.is_empty() && panel.refs.loaded;
    popup(theme)
        .id("diff-base-picker")
        .w(dp(288.))
        .flex()
        .flex_col()
        .text_sm()
        .text_color(theme.foreground)
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            if !this.over_trigger {
                this.menu = None;
                cx.notify();
            }
        }))
        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                this.menu = None;
                cx.notify();
            }
        }))
        .child(
            div().flex_none().px_3().pt(dp(8.)).child(
                div()
                    .relative()
                    .top(px(-1.))
                    .pb(dp(6.))
                    .border_b_1()
                    .border_color(underline)
                    .child(div().absolute().top(dp(6.)).left_0().child(icon(
                        "search",
                        dp(16.),
                        theme.muted_foreground.opacity(0.55),
                    )))
                    .child(
                        div().h(dp(26.)).pl(dp(20.)).text_sm().child(
                            Input::new(&panel.ref_query)
                                .appearance(false)
                                .px_0()
                                .h(dp(26.)),
                        ),
                    ),
            ),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .border_b_1()
                .border_color(theme.border.opacity(0.7))
                .pl_3()
                .pr(dp(26.))
                .pt_2()
                .pb(dp(6.))
                .text_size(dp(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(div().w(dp(16.)))
                .child(div().flex_1().child("BRANCH"))
                .child("REMOTE"),
        )
        .child(
            div()
                .id("base-list")
                .flex()
                .flex_col()
                .max_h(dp(256.))
                .overflow_y_scroll()
                .p_1()
                .children(rows)
                .when(empty, |list| {
                    list.child(
                        div()
                            .px_2()
                            .py_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(t("No matching refs.")),
                    )
                }),
        )
        .into_any_element()
}

pub fn render(
    panel: &mut DiffPanel,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<DiffPanel>,
) -> AnyElement {
    let resolved = panel.resolved(cx);
    let is_git = matches!(resolved, Resolved::Git { .. });
    let label = scope_label(panel, cx);
    let commit_sha = match &resolved {
        Resolved::Git {
            kind: GitKind::Commit,
            sha,
            ..
        } => sha.clone(),
        _ => None,
    };
    let selected_base = match &resolved {
        Resolved::Git { base, .. } => base.clone(),
        Resolved::Turn { .. } | Resolved::ToolCall(_) => None,
    };
    let can_pick_base = matches!(
        resolved,
        Resolved::Git {
            kind: GitKind::Branch,
            ..
        }
    ) && panel.cwd(cx).is_some();
    let head = panel
        .source()
        .and_then(|source| source.head_ref.clone())
        .unwrap_or_else(|| "HEAD".into());
    let base_label: SharedString = panel
        .source()
        .and_then(|source| source.base_ref.clone())
        .or_else(|| selected_base.clone())
        .unwrap_or_else(|| crate::i18n::meaning(0x7dab_178e_a684_3399, "Automatic").into())
        .into();
    let menu = panel.menu;
    if panel.focus_menu && matches!(menu, Some(Menu::Scope | Menu::Turns | Menu::Commits)) {
        panel.focus_menu = false;
        panel.menu_focus.focus(window, cx);
    }
    let track = cx.listener(|this, hovered: &bool, _, cx| {
        this.over_trigger = *hovered;
        cx.notify();
    });
    let scope_trigger = div()
        .relative()
        .flex_none()
        .min_w_0()
        .child(
            xs_button(
                "diff-scope",
                label.clone(),
                true,
                matches!(menu, Some(Menu::Scope | Menu::Turns | Menu::Commits)),
                theme,
            )
            .on_hover(track)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(Menu::Scope, cx))),
        )
        .child({
            let left = panel.scope_left.clone();
            gpui_kit::canvas(
                move |bounds, _, _| left.set(f32::from(bounds.left())),
                |_, _, _, _| {},
            )
            .absolute()
            .size_full()
        })
        .children(
            matches!(menu, Some(Menu::Scope | Menu::Turns | Menu::Commits)).then(|| {
                deferred(
                    div()
                        .absolute()
                        .top(dp(28.))
                        .left_0()
                        .track_focus(&panel.menu_focus)
                        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            this.on_menu_key(event, cx);
                        }))
                        .child(scope_menu(panel, theme, window, cx)),
                )
                .with_priority(1)
            }),
        );
    let pr_mode = panel.pull_request.is_some();
    let mut left = div().flex().flex_1().min_w_0().items_center().gap_3();
    if pr_mode {
        // `PullRequestCodeTab`'s header: the commit scope, then the file count.
        let files = panel.all_entries().len();
        left = left
            .child(
                xs_button("pr-commits", t("All commits").into(), false, false, theme)
                    .tip("Showing every commit"),
            )
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(tr!("{section} files", section = files)),
            );
    } else {
        left = left.child(scope_trigger);
    }
    if let Some(sha) = &commit_sha {
        left = left.child(
            div()
                .flex_none()
                .font_family(mono_font())
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(sha.chars().take(7).collect::<String>()),
        );
    }
    if can_pick_base {
        let track = cx.listener(|this, hovered: &bool, _, cx| {
            this.over_trigger = *hovered;
            cx.notify();
        });
        let compare_tip = format!("{head} → {base_label}");
        left = left.child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(
                    div()
                        .id("diff-compare")
                        .flex_none()
                        .child("vs")
                        .tip(compare_tip),
                )
                .child(
                    div()
                        .relative()
                        .flex_none()
                        .child(
                            xs_button(
                                "diff-base",
                                base_label.clone(),
                                false,
                                menu == Some(Menu::Base),
                                theme,
                            )
                            .max_w(dp(192.))
                            .on_hover(track)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.toggle_menu(Menu::Base, cx);
                                    if this.menu == Some(Menu::Base) {
                                        this.ref_query.update(cx, |input, cx| {
                                            input.set_value("", window, cx);
                                            input.focus(window, cx);
                                        });
                                    }
                                },
                            )),
                        )
                        .children((menu == Some(Menu::Base)).then(|| {
                            deferred(div().absolute().top(dp(28.)).left_0().child(base_picker(
                                panel,
                                &head,
                                selected_base.as_deref(),
                                theme,
                                window,
                                cx,
                            )))
                            .with_priority(1)
                        })),
                ),
        );
    }
    let (additions, deletions) = panel.line_stat();
    let has_files = !panel.all_entries().is_empty();
    let all_collapsed = panel.all_collapsed(cx);
    let split = panel.split(cx);
    let wrap = panel.word_wrap(cx);
    let whitespace = panel.ignore_whitespace(cx);
    let tests = panel.test_file_count();
    let hide_tests = panel.hide_tests(cx);
    let tree_open = panel.tree_open(cx);
    let refreshing = panel.is_refreshing();
    let seg_hover = if theme.is_dark() {
        gpui_kit::white().opacity(0.035)
    } else {
        theme.background.opacity(0.55)
    };
    let segment = |id: &'static str, glyph: &'static str, active: bool, label: &'static str| {
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .h(dp(24.))
            .w(dp(32.))
            .rounded(dp(6.))
            .cursor_pointer()
            .when(active, |seg| seg.bg(segmented_active(theme)))
            .when(!active, |seg| seg.hover(move |style| style.bg(seg_hover)))
            .child(icon(
                glyph,
                dp(14.),
                if active {
                    theme.muted_foreground
                } else {
                    theme.muted_foreground.opacity(0.6)
                },
            ))
            .tip(label)
    };
    let mut right = div().flex().flex_none().items_center().gap_1();
    if has_files {
        right = right.child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .mr_1()
                .font_family(mono_font())
                .text_size(dp(11.))
                .child(
                    div()
                        .text_color(view::addition_foreground(theme))
                        .child(format!("+{}", view::compact_count(additions))),
                )
                .child(
                    div()
                        .text_color(view::deletion_foreground(theme))
                        .child(format!("-{}", view::compact_count(deletions))),
                ),
        );
    }
    if is_git {
        right = right.child(
            refresh_button(refreshing, theme)
                .tip(if refreshing {
                    t("Refreshing diff…")
                } else {
                    t("Refresh diff")
                })
                .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
        );
    }
    if has_files {
        let label = if all_collapsed {
            t("Expand all files")
        } else {
            t("Collapse all files")
        };
        right = right.child(
            ghost_button(
                "diff-collapse-all",
                if all_collapsed {
                    "chevrons-up-down"
                } else {
                    "chevrons-down-up"
                },
                theme,
            )
            .tip(label)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_all(cx))),
        );
    }
    right = right
        .child(
            div()
                .flex()
                .flex_none()
                .gap(dp(2.))
                .p(dp(2.))
                .rounded(dp(10.))
                .bg(segmented_track(theme))
                .child(
                    segment("diff-stacked", "rows-3", !split, t("Stacked diff view"))
                        .on_click(cx.listener(|this, _, _, cx| this.set_layout(false, cx))),
                )
                .child(
                    segment("diff-split", "columns-2", split, t("Split diff view"))
                        .on_click(cx.listener(|this, _, _, cx| this.set_layout(true, cx))),
                ),
        )
        .child(
            tool("diff-wrap", "text-wrap", wrap, theme)
                .tip(if wrap {
                    t("Disable line wrapping")
                } else {
                    t("Enable line wrapping")
                })
                .on_click(cx.listener(move |this, _, _, cx| this.set_wrap(!wrap, cx))),
        )
        .child(
            tool("diff-whitespace", "pilcrow", whitespace, theme)
                .tip(if whitespace {
                    t("Show whitespace changes")
                } else {
                    t("Hide whitespace changes")
                })
                .on_click(cx.listener(move |this, _, _, cx| this.set_whitespace(!whitespace, cx))),
        );
    if tests > 0 {
        let label = if hide_tests {
            tr!("Show {count} hidden test files", count = tests)
        } else {
            t("Hide test files").to_owned()
        };
        right = right.child(
            tool("diff-hide-tests", "flask-conical-off", hide_tests, theme)
                .tip(label)
                .on_click(cx.listener(move |this, _, _, cx| this.set_hide_tests(!hide_tests, cx))),
        );
    }
    if has_files {
        right = right.child(
            tool("diff-tree", "folder-tree", tree_open, theme)
                .tip(if tree_open {
                    t("Hide file tree")
                } else {
                    t("Show file tree")
                })
                .on_click(cx.listener(move |this, _, _, cx| this.set_tree_open(!tree_open, cx))),
        );
    }
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .gap_2()
        .map(|row| {
            if pr_mode {
                row.h(dp(40.))
                    .px_4()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
            } else {
                row.h(dp(28.)).mb_3().px_2()
            }
        })
        .child(left)
        .child(right)
        .into_any_element()
}

use super::view;
