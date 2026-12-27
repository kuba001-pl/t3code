//! The right panel's Subagents surface (`ThreadSubagentsPanel.tsx`): every subagent the thread
//! started, over all its turns.
//!
//! Not ported: opening a task on a linked environment.

pub mod bar;
pub mod card;
pub mod lineage;
pub mod logic;

use std::collections::{HashMap, HashSet};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Task, Window, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use self::logic::{Member, Overview, Row, Stop, Timing, is_active, text};
use crate::context_menu::{self, Item, KeyOutcome, MenuState};
use crate::i18n::t;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::session::{Machine, Session, request};
use crate::settings::widgets::ghost_button;
use crate::theme::Theme;
use crate::ui::{
    Badge, Sign, Tipped, driver_icon, icon, middle_truncate, signed, theme, thread_card,
    thread_card_line, tip_box,
};

const CARD_DELAY: std::time::Duration = std::time::Duration::from_millis(300);

/// Where a click asks to open a thread (`SideThreadOpenIntent`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    Primary,
    Alternate,
    Panel,
    Main,
}

impl Intent {
    /// What a click with these modifiers asks for.
    pub fn of(event: &ClickEvent, cx: &App) -> Self {
        if event.modifiers().secondary(cx) {
            Self::Alternate
        } else {
            Self::Primary
        }
    }
}

pub struct OpenSubagent {
    pub thread: ThreadId,
    pub intent: Intent,
}

/// `getClientSettings().sideThreadOpenTarget`: whether `intent` opens the thread in the panel.
pub fn opens_in_panel(intent: Intent, cx: &mut App) -> bool {
    let main = crate::settings::store::client_value("sideThreadOpenTarget", cx) == "main";
    match intent {
        Intent::Primary => !main,
        Intent::Alternate => main,
        Intent::Panel => true,
        Intent::Main => false,
    }
}

/// `--info`.
fn info() -> Hsla {
    gpui_kit::rgb(crate::theme::INFO).into()
}

/// `STATUS_VISUALS[status].dotClass`.
fn dot_ink(status: &str, theme: &Theme) -> Hsla {
    match status {
        "pending" | "running" | "waiting" => info(),
        "completed" => gpui_kit::rgb(0x00_bc_7d).into(),
        "failed" => theme.destructive,
        _ => theme.muted_foreground.opacity(0.45),
    }
}

/// What a subagent runs on.
#[derive(Clone, Default)]
struct Account {
    driver: Option<String>,
    sign: Option<Sign>,
    /// Some account of the machine has a sign: the status goes above it on every mark.
    crowded: bool,
}

impl Account {
    fn of(machine: &Machine, instance: &str) -> Self {
        let mut all = machine.providers.iter();
        Self {
            driver: all
                .find(|provider| provider.instance_id == instance)
                .map(|provider| provider.driver.clone()),
            sign: Sign::of(machine, instance),
            crowded: Sign::any(machine),
        }
    }

    fn mark(&self, size: gpui_kit::Pixels, theme: &Theme) -> AnyElement {
        let Some(driver) = &self.driver else {
            return icon("bot", size, theme.muted_foreground).into_any_element();
        };
        let badge = Badge {
            reach: 3.,
            height: 12.,
            edge: theme.card,
        };
        let glyph = driver_icon(driver, size, theme);
        signed(glyph, self.sign.as_ref(), 1., badge, theme).into_any_element()
    }

    /// The status sits on the corner the signs leave free.
    fn place(&self, dot: gpui_kit::Div, reach: f32) -> gpui_kit::Div {
        if self.crowded {
            dot.top(dp(-reach))
        } else {
            dot.bottom(dp(-reach))
        }
    }
}

fn avatar(account: &Account, status: &str, theme: &Theme) -> gpui_kit::Div {
    portrait(account, theme).child(
        account
            .place(div().absolute().right(dp(-3.)), 3.)
            .size(dp(12.))
            .rounded_full()
            .border_2()
            .border_color(theme.background)
            .bg(dot_ink(status, theme)),
    )
}

/// The avatar without its status.
fn portrait(account: &Account, theme: &Theme) -> gpui_kit::Div {
    div()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(24.))
        .rounded_full()
        .border_1()
        .border_color(theme.border.opacity(0.7))
        .bg(theme.muted)
        .child(account.mark(dp(14.), theme))
}

pub struct Subagents {
    session: Entity<Session>,
    pub thread: ThreadId,
    overview: Overview,
    /// The versions of the shell and the thread the overview was made from.
    seen: Option<(u64, u64)>,
    /// The threads that already have a tab.
    open: HashSet<ThreadId>,
    /// Workflow rows the user opened or closed; one starts open while it runs.
    expanded: HashMap<String, bool>,
    /// Phases likewise, by row and phase.
    phases: HashMap<(String, i64), bool>,
    stopping: Option<String>,
    menu: Option<(MenuState, ThreadId)>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    tick: Option<Task<()>>,
    /// The row whose card is up, and the rest that brings it up.
    card: Option<String>,
    resting: Option<Task<()>>,
}

impl EventEmitter<OpenSubagent> for Subagents {}

impl Subagents {
    pub fn new(session: Entity<Session>, thread: ThreadId, cx: &mut Context<Self>) -> Self {
        cx.observe(&session, |this, _, cx| this.refresh(cx))
            .detach();
        let model = session.read(cx).thread.clone();
        cx.observe(&model, |this, _, cx| this.refresh(cx)).detach();
        let mut this = Self {
            session,
            thread,
            overview: Overview::default(),
            seen: None,
            open: HashSet::new(),
            expanded: HashMap::new(),
            phases: HashMap::new(),
            stopping: None,
            menu: None,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            tick: None,
            card: None,
            resting: None,
        };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let thread = session.thread.read(cx);
        let versions = Some((session.shell_version, thread.facts));
        if self.seen == versions {
            return;
        }
        self.seen = versions;
        let detail = thread.detail.as_ref();
        let detail = detail.filter(|detail| detail.thread.id == self.thread);
        let (runs, agents) = detail.map_or((&[][..], &[][..]), |detail| {
            (&detail.runs[..], &detail.subagents[..])
        });
        let next = logic::overview(&self.thread, runs, agents, session.shell.threads.values());
        if next.rows != self.overview.rows || next.descendants != self.overview.descendants {
            self.overview = next;
            cx.notify();
        }
    }

    pub fn set_open(&mut self, open: HashSet<ThreadId>, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            cx.notify();
        }
    }

    fn shell<'a>(&self, thread: Option<&ThreadId>, cx: &'a App) -> Option<&'a ThreadShell> {
        self.session.read(cx).shell.threads.get(thread?)
    }

    /// Running rows count on: seconds for the first minute, then minutes.
    fn schedule_tick(&mut self, cx: &mut Context<Self>) {
        let now = crate::time::now_ms();
        let steps = self
            .overview
            .rows
            .iter()
            .filter_map(|row| row.workflow.as_ref());
        let started = self
            .overview
            .rows
            .iter()
            .chain(self.overview.descendants.values().flatten())
            .map(|row| &row.timing)
            .chain(
                steps
                    .flat_map(logic::Workflow::members)
                    .map(|member| &member.timing),
            )
            .filter(|timing| timing.live)
            .filter_map(|timing| timing.started);
        let wait = started
            .map(|started| {
                let elapsed = (now - started).max(0);
                let every = if elapsed < 60_000 { 1_000 } else { 60_000 };
                every - elapsed % every
            })
            .min();
        self.tick = wait.map(|wait| {
            let wait = std::time::Duration::from_millis(wait.unsigned_abs());
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
        });
    }

    /// What a subagent's own tab says about it: its icon, status, time and stop button.
    pub fn header(&mut self, thread: &ThreadId, theme: &Theme, cx: &mut Context<Self>) -> Header {
        self.schedule_tick(cx);
        let below = self.overview.descendants.values().flatten();
        let row = self.overview.rows.iter().chain(below);
        let row = row.clone().find(|row| row.thread.as_ref() == Some(thread));
        let steps = self
            .overview
            .rows
            .iter()
            .filter_map(|row| row.workflow.as_ref());
        let step = steps
            .flat_map(logic::Workflow::members)
            .find(|member| member.thread.as_ref() == Some(thread));
        let (status, timing, stop) = match (row, step) {
            (Some(row), _) => (row.status, row.timing.clone(), row.stop.clone()),
            (None, Some(step)) => {
                let stop = is_active(step.status).then(|| Stop::Thread(thread.clone()));
                (step.status, step.timing.clone(), stop)
            }
            _ => ("idle", Timing::default(), None),
        };
        let shell = self.shell(Some(thread), cx);
        let instance = shell.map(|shell| shell.provider_instance_id.clone());
        let account = instance
            .map(|instance| Account::of(self.session.read(cx), &instance))
            .unwrap_or_default();
        let glyph = div()
            .relative()
            .flex_none()
            .size(dp(16.))
            .child(account.mark(dp(16.), theme))
            .child(
                account
                    .place(div().absolute().right(dp(-4.)), 4.)
                    .size(dp(8.))
                    .rounded_full()
                    .border_2()
                    .border_color(theme.background)
                    .bg(dot_ink(status, theme)),
            );
        let ink = match status {
            "failed" => theme.destructive,
            _ if is_active(status) => info(),
            _ => theme.muted_foreground,
        };
        let line = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .text_size(dp(11.))
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(div().text_color(ink).child(logic::status_label(status)))
            .children(
                timing
                    .label(crate::time::now_ms())
                    .map(|elapsed| format!("\u{b7} {elapsed}")),
            );
        let stop = stop.filter(|_| self.may_stop(cx)).map(|stop| {
            let label = match stop {
                Stop::Workflow { .. } => t("Stop entire workflow"),
                _ => t("Stop subagent"),
            };
            let key = format!("thread:{thread}");
            let idle = self.stopping.is_none();
            ghost_button("subagent-tab-stop", None, None, 24., theme)
                .child(div().size(dp(10.)).rounded(px(1.)).bg(theme.destructive))
                .tip(label)
                .when(!idle, |button| button.opacity(0.64))
                .on_click(cx.listener(move |this, _, _, cx| this.stop(key.clone(), &stop, cx)))
                .into_any_element()
        });
        Header {
            glyph: glyph.into_any_element(),
            line: line.into_any_element(),
            stop,
        }
    }

    fn may_stop(&self, cx: &App) -> bool {
        !self.session.read(cx).grants.deny("orchestration:operate")
    }

    fn stop(&mut self, key: String, stop: &Stop, cx: &mut Context<Self>) {
        if self.stopping.is_some() {
            return;
        }
        self.stopping = Some(key);
        cx.notify();
        match stop {
            Stop::Workflow { subagent } => {
                let input = json!({ "threadId": self.thread, "subagentId": subagent });
                let method = "orchestration.stopWorkflow";
                request(
                    &self.session,
                    method,
                    input,
                    cx,
                    |this: &mut Self, result, cx| {
                        this.stopped(result.err(), t("Could not stop workflow"), cx);
                    },
                );
            }
            Stop::Subagent(agent) => {
                let owned = agent["origin"] == "app_owned";
                let child = logic::child_thread(agent).filter(|_| owned);
                let Some(run) = agent["runId"].as_str() else {
                    if let Some(child) = child {
                        self.stop_thread(&child, cx);
                    }
                    return;
                };
                let fields = json!({ "runId": run, "subagentId": agent["id"] });
                // The parent ends the task even when its child lost track of it.
                self.command(
                    "subagent.stop",
                    &self.thread.clone(),
                    fields,
                    cx,
                    move |this, error, cx| match &child {
                        Some(child) => this.stop_thread(child, cx),
                        None => this.stopped(error, t("Could not stop subagent"), cx),
                    },
                );
            }
            Stop::Thread(thread) => self.stop_thread(thread, cx),
        }
    }

    fn stop_thread(&mut self, thread: &ThreadId, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let run = session
            .shell
            .threads
            .get(thread)
            .and_then(|t| t.active_run_id.clone());
        let (kind, fields) = if session.supports("threadStop") {
            ("thread.stop", json!({}))
        } else if let Some(run) = run {
            ("run.interrupt", json!({ "runId": run, "holdQueue": true }))
        } else {
            self.stopped(None, "", cx);
            return;
        };
        self.command(kind, thread, fields, cx, |this, error, cx| {
            this.stopped(error, t("Could not stop subagent"), cx);
        });
    }

    fn command(
        &self,
        kind: &'static str,
        thread: &ThreadId,
        mut fields: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Option<String>, &mut Context<Self>) + 'static,
    ) {
        fields["type"] = kind.into();
        fields["commandId"] = crate::issues::uuid_v4().into();
        fields["threadId"] = json!(thread);
        let method = "orchestration.dispatchCommand";
        request(
            &self.session,
            method,
            fields,
            cx,
            |this: &mut Self, result, cx| {
                on_done(this, result.err(), cx);
            },
        );
    }

    fn stopped(&mut self, error: Option<String>, title: &'static str, cx: &mut Context<Self>) {
        self.stopping = None;
        if error.is_some() {
            crate::toast::show(
                crate::toast::Toast::new(crate::toast::Kind::Error, title),
                cx,
            );
        }
        cx.notify();
    }

    fn pick(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some((_, thread)) = self.menu.take() {
            let intent = if id == "main" {
                Intent::Main
            } else {
                Intent::Panel
            };
            cx.emit(OpenSubagent { thread, intent });
            cx.notify();
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some((menu, _)) = self.menu.as_mut() else {
            return;
        };
        match menu.key(&event.keystroke.key) {
            KeyOutcome::Pick(id) => self.pick(&id, cx),
            KeyOutcome::Dismiss => self.menu = None,
            KeyOutcome::Moved | KeyOutcome::Ignored => {}
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// `resolveSubagentMetadata`: where a child works, as far as its parent does not.
    fn place(&self, child: Option<&ThreadShell>, cx: &App) -> Vec<(&'static str, String)> {
        let (Some(child), Some(parent)) = (child, self.shell(Some(&self.thread), cx)) else {
            return Vec::new();
        };
        let projects = &self.session.read(cx).shell.projects;
        let project = |thread: &ThreadShell| projects.iter().find(|p| p.id == thread.project_id);
        let folder = |thread: &ThreadShell| {
            let own = thread.worktree_path.clone();
            own.or_else(|| Some(project(thread)?.workspace_root.clone()))
        };
        let mut place = Vec::new();
        if let Some(own) = project(child).filter(|_| child.project_id != parent.project_id) {
            place.push(("folder", own.title.clone()));
        }
        if let Some(at) = folder(child).filter(|at| folder(parent).is_some_and(|p| p != *at)) {
            let name = at.trim_end_matches('/').rsplit('/').next();
            let name = name.unwrap_or(&at).to_owned();
            place.push(match child.branch.clone() {
                Some(branch) => ("git-branch", branch),
                None => ("folder", name),
            });
        }
        place
    }

    /// A model's short name on a provider instance.
    fn model_name(&self, instance: &str, model: &str, cx: &App) -> String {
        let providers = &self.session.read(cx).providers;
        let provider = providers
            .iter()
            .find(|p| p.instance_id.as_ref() as &str == instance);
        let known = provider.and_then(|p| p.models.iter().find(|m| m.slug == model));
        known.map_or_else(
            || model.to_owned(),
            |known| {
                let driver = provider.map(|p| p.driver.as_str()).unwrap_or_default();
                crate::model_name::trigger_name(&known.name, known.short_name.as_deref(), driver)
            },
        )
    }

    fn rest(&mut self, key: &str, hovered: bool, cx: &mut Context<Self>) {
        self.resting = None;
        if hovered {
            let key = key.to_owned();
            self.resting = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(CARD_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    this.card = Some(key);
                    cx.notify();
                });
            }));
        } else if self.card.take_if(|card| card == key).is_some() {
            cx.notify();
        }
    }

    /// `SubagentRowLayout`, opening `thread` when there is one.
    fn layout(
        &self,
        parts: Parts,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let hover = theme.accent.opacity(0.6);
        let group: SharedString = format!("subagent-{}", parts.key).into();
        #[allow(clippy::cast_precision_loss)]
        let level = parts.depth.min(3) as f32;
        let actions = !parts.actions.is_empty();
        let hide = |line: gpui_kit::Div| {
            line.when(actions, |line| {
                line.group_hover(group.clone(), Styled::invisible)
            })
        };
        let first = div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(dp(6.))
            .h(dp(20.))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(parts.title.clone()),
            )
            .children(parts.badges)
            .children((!parts.trailing.is_empty()).then(|| {
                hide(
                    div()
                        .ml_auto()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .text_size(dp(11.))
                        .line_height(dp(16.)),
                )
                .children(parts.trailing)
            }));
        let second = (!parts.meta.is_empty() || parts.updated.is_some()).then(|| {
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(dp(6.))
                .overflow_hidden()
                .text_size(dp(11.))
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .children(parts.meta)
                .children(parts.updated.map(|updated| {
                    hide(div().ml_auto().flex_none().whitespace_nowrap()).child(updated)
                }))
        });
        let row = div()
            .id(SharedString::from(format!("subagent-row-{}", parts.key)))
            .group(group.clone())
            .relative()
            .flex()
            .w_full()
            .items_center()
            .gap(dp(10.))
            .rounded(dp(6.))
            .py(dp(6.))
            .pr(dp(6.))
            .pl(dp(8. + level * 20.))
            .hover(move |style| style.bg(hover))
            .when(parts.rail, |row| {
                row.child(
                    div()
                        .flex_none()
                        .ml(dp(-8.))
                        .h(dp(28.))
                        .w(px(1.))
                        .bg(theme.border.opacity(0.7)),
                )
            })
            .when(!parts.rail && level > 0., |row| {
                row.child(
                    div()
                        .absolute()
                        .top_0()
                        .left(dp(20. + (level - 1.) * 20.))
                        .h(gpui_kit::relative(0.5))
                        .w(dp(8.))
                        .rounded_bl(dp(4.))
                        .border_l_1()
                        .border_b_1()
                        .border_color(theme.border.opacity(0.7)),
                )
            })
            .child(parts.avatar)
            .child(div().flex_1().min_w_0().child(first).children(second))
            .children(parts.end)
            .when(actions, |row| {
                row.child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right(dp(if parts.expandable { 36. } else { 4. }))
                        .flex()
                        .items_center()
                        .gap(dp(2.))
                        .invisible()
                        .group_hover(group, Styled::visible)
                        .children(parts.actions),
                )
            })
            .on_hover({
                let key = parts.key.clone();
                cx.listener(move |this, hovered: &bool, _, cx| this.rest(&key, *hovered, cx))
            })
            .when(
                self.card.as_ref() == Some(&parts.key) && self.menu.is_none(),
                |row| {
                    row.child(
                        div()
                            .absolute()
                            .top(gpui_kit::relative(0.5))
                            .left(dp(4. + level * 20.))
                            .child(gpui_kit::deferred(
                                gpui_kit::anchored()
                                    .anchor(gpui_kit::Anchor::RightCenter)
                                    .snap_to_window_with_margin(dp(4.))
                                    .child(parts.card.render(parts.title, theme)),
                            )),
                    )
                },
            );
        let Some(thread) = parts.thread else {
            return row;
        };
        let (middle, right) = (thread.clone(), thread.clone());
        row.cursor_pointer()
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                (this.card, this.resting) = (None, None);
                let intent = if event.modifiers().secondary(cx) {
                    Intent::Alternate
                } else {
                    Intent::Primary
                };
                cx.emit(OpenSubagent {
                    thread: thread.clone(),
                    intent,
                });
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |_, _, _, cx| {
                    cx.emit(OpenSubagent {
                        thread: middle.clone(),
                        intent: Intent::Alternate,
                    });
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let items = vec![
                        Item::new("panel", t("Open in side panel")),
                        Item::new("main", t("Open in main view")),
                    ];
                    this.menu = Some((MenuState::new(items, event.position), right.clone()));
                    window.focus(&this.focus, cx);
                    cx.notify();
                }),
            )
    }

    fn open_dot(&self, thread: Option<&ThreadId>, theme: &Theme) -> Option<AnyElement> {
        thread
            .filter(|thread| self.open.contains(*thread))
            .map(|_| {
                div()
                    .flex_none()
                    .size(dp(6.))
                    .rounded_full()
                    .bg(theme.primary.opacity(0.7))
                    .into_any_element()
            })
    }

    fn identify(&self, row: &Row, cx: &App) -> Identity {
        let shell = self.shell(row.thread.as_ref(), cx).cloned();
        let agent = row.agent.as_ref();
        let filled = |title: &str| (!title.trim().is_empty()).then(|| title.trim().to_owned());
        let title = agent
            .filter(|_| row.workflow.is_some())
            .and_then(|agent| filled(text(&agent["workflow"], "name")))
            .or_else(|| filled(&shell.as_ref()?.title))
            .or_else(|| filled(text(agent?, "title")))
            .or_else(|| Some(logic::prompt_title(&filled(text(agent?, "prompt"))?)))
            .unwrap_or_else(|| t("Subagent").into());
        let title = logic::display_title(&title);
        // A child the app runs can be switched to another model; a provider's own keeps its own.
        let own = agent.map(|agent| agent["modelSelection"].clone());
        let current = shell
            .as_ref()
            .and_then(|shell| serde_json::to_value(&shell.model_selection).ok());
        let selection = match agent {
            Some(agent) if agent["origin"] != "app_owned" => own.or(current),
            _ => current.or(own),
        }
        .unwrap_or_default();
        let instance = selection["instanceId"]
            .as_str()
            .or_else(|| agent?["providerInstanceId"].as_str())
            .unwrap_or_default();
        let model = agent
            .and_then(|agent| filled(text(agent, "model")))
            .or_else(|| filled(text(&selection, "model")));
        let model = self.model_name(instance, model.as_deref().unwrap_or_default(), cx);
        let mut account = Account::of(self.session.read(cx), instance);
        if account.driver.is_none() {
            account.driver = agent.and_then(|agent| Some(agent["driver"].as_str()?.to_owned()));
        }
        Identity {
            title,
            account,
            model,
            shell,
        }
    }

    fn card_of(&self, row: &Row, who: &Identity, cx: &App) -> Card {
        let Some(agent) = &row.agent else {
            let label = attention(who.shell.as_ref());
            return Card::Status(label.unwrap_or_else(|| logic::status_label(row.status)));
        };
        Card::Agent {
            account: who.account.clone(),
            model: who.model.clone(),
            status: row.status,
            elapsed: row.timing.label(crate::time::now_ms()),
            place: self.place(who.shell.as_ref(), cx),
            preview: logic::raw_preview(Some(agent)),
        }
    }

    fn row(
        &self,
        row: &Row,
        depth: usize,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let who = self.identify(row, cx);
        let card = self.card_of(row, &who, cx);
        let Identity {
            title,
            account,
            model,
            shell,
        } = who;
        let agent = row.agent.as_ref();
        let remote = agent.and_then(|agent| agent["remoteChild"]["label"].as_str());
        let here = self
            .shell(Some(&self.thread), cx)
            .and_then(|shell| shell.branch.clone());
        let branch = shell
            .as_ref()
            .and_then(|shell| shell.branch.clone())
            .filter(|branch| Some(branch) != here.as_ref());
        let attention = attention(shell.as_ref());
        let failed = row.status == "failed";
        let detail_ink = if failed {
            theme.destructive.opacity(0.9)
        } else {
            theme.muted_foreground.opacity(0.85)
        };
        let mut meta = Vec::new();
        let named = !model.is_empty() && remote.is_none();
        if named {
            meta.push(div().flex_none().child(model.clone()).into_any_element());
        }
        let branched = branch.is_some();
        if let Some(branch) = branch {
            meta.push(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(dp(2.))
                    .max_w(dp(112.))
                    .font_family(mono_font())
                    .child(icon("git-branch", dp(10.), theme.muted_foreground))
                    .child(middle_truncate(branch))
                    .into_any_element(),
            );
        }
        if let Some(preview) = logic::preview(agent, shell.as_ref()) {
            meta.push(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(detail_ink)
                    .child(if named || branched {
                        format!("\u{b7} {preview}")
                    } else {
                        preview
                    })
                    .into_any_element(),
            );
        }
        let mut badges: Vec<AnyElement> = self
            .open_dot(row.thread.as_ref(), theme)
            .into_iter()
            .collect();
        if row.children > 0 {
            badges.push(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(dp(2.))
                    .text_size(dp(11.))
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(icon("git-fork", dp(12.), theme.muted_foreground))
                    .child(row.children.to_string())
                    .into_any_element(),
            );
        }
        if let Some(remote) = remote {
            badges.push(
                div()
                    .flex_none()
                    .text_size(dp(11.))
                    .text_color(theme.muted_foreground)
                    .child(tr!("on {}", _ = remote))
                    .into_any_element(),
            );
        }
        let expanded = row.workflow.as_ref().map(|_| {
            self.expanded
                .get(&row.key)
                .copied()
                .unwrap_or(row.subtree_active)
        });
        let now = crate::time::now();
        let parts = Parts {
            key: row.key.clone(),
            depth,
            rail: false,
            avatar: avatar(&account, row.status, theme),
            card,
            title,
            badges,
            trailing: trailing(row, attention, theme),
            meta,
            updated: row
                .updated
                .as_deref()
                .filter(|_| !row.active)
                .map(|at| crate::time::relative_ago(at, now)),
            end: expanded.map(|expanded| {
                let key = row.key.clone();
                ghost_button(
                    SharedString::from(format!("subagent-expand-{key}")),
                    Some(if expanded {
                        "chevron-up"
                    } else {
                        "chevron-down"
                    }),
                    None,
                    20.,
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.expanded.insert(key.clone(), !expanded);
                    cx.notify();
                }))
                .into_any_element()
            }),
            expandable: expanded.is_some(),
            actions: self.actions(row, theme, cx),
            thread: row.thread.clone().filter(|_| remote.is_none()),
        };
        let mut out = vec![self.layout(parts, theme, cx).into_any_element()];
        if let Some(workflow) = row.workflow.as_ref().filter(|_| expanded == Some(true)) {
            for phase in workflow
                .phases
                .iter()
                .filter(|phase| !phase.members.is_empty())
            {
                let at = (row.key.clone(), phase.index);
                let open = self.phases.get(&at).copied().unwrap_or(phase.running);
                out.push(self.phase(phase, at, open, depth + 1, theme, cx));
                if open {
                    self.members(&phase.members, row, &account, depth, theme, &mut out, cx);
                }
            }
            self.members(&workflow.loose, row, &account, depth, theme, &mut out, cx);
        }
        out
    }

    fn phase(
        &self,
        phase: &logic::Phase,
        at: (String, i64),
        open: bool,
        depth: usize,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (hover, foreground) = (theme.accent.opacity(0.5), theme.foreground);
        let glyph = if open {
            "chevron-down"
        } else {
            "chevron-right"
        };
        let elapsed = logic::phase_timing(phase).label(crate::time::now_ms());
        #[allow(clippy::cast_precision_loss)]
        let indent = dp(8. + depth.min(3) as f32 * 20.);
        div()
            .id(SharedString::from(format!(
                "subagent-phase-{}-{}",
                at.0, at.1
            )))
            .flex()
            .w_full()
            .h(dp(28.))
            .items_center()
            .gap(dp(6.))
            .rounded(dp(6.))
            .pl(indent)
            .pr_2()
            .text_size(dp(11.))
            .line_height(dp(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(move |style| style.bg(hover).text_color(foreground))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.phases.insert(at.clone(), !open);
                cx.notify();
            }))
            .child(
                div()
                    .flex_none()
                    .ml(dp(-8.))
                    .h(dp(20.))
                    .w(px(1.))
                    .bg(theme.border.opacity(0.7)),
            )
            .child(icon(glyph, dp(12.), theme.muted_foreground))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(phase.title.clone()),
            )
            .child(format!("{}/{}", phase.settled, phase.members.len()))
            .children(elapsed)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn members(
        &self,
        members: &[Member],
        row: &Row,
        account: &Account,
        depth: usize,
        theme: &Theme,
        out: &mut Vec<AnyElement>,
        cx: &mut Context<Self>,
    ) {
        for (index, member) in members.iter().enumerate() {
            let failed = member.status == "failed";
            let (ink, detail_ink) = if failed {
                (theme.destructive, theme.destructive.opacity(0.9))
            } else {
                (theme.muted_foreground, theme.muted_foreground.opacity(0.85))
            };
            let elapsed = member.timing.label(crate::time::now_ms());
            let label = logic::status_label(member.status);
            let instance = row
                .agent
                .as_ref()
                .map(|agent| text(agent, "providerInstanceId"));
            let instance = instance.unwrap_or_default();
            let parts = Parts {
                key: format!("{}-{}-{index}", row.key, member.title),
                depth: depth + 1,
                rail: true,
                avatar: avatar(account, member.status, theme),
                title: member.title.clone(),
                badges: self
                    .open_dot(member.thread.as_ref(), theme)
                    .into_iter()
                    .collect(),
                trailing: vec![
                    div()
                        .text_color(ink)
                        .child(elapsed.clone().unwrap_or_else(|| label.to_owned()))
                        .into_any_element(),
                ],
                meta: member
                    .detail
                    .clone()
                    .map(|detail| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(detail_ink)
                            .child(detail)
                            .into_any_element()
                    })
                    .into_iter()
                    .collect(),
                updated: None,
                card: Card::Agent {
                    account: account.clone(),
                    model: self.model_name(
                        instance,
                        member.model.as_deref().unwrap_or_default(),
                        cx,
                    ),
                    status: member.status,
                    elapsed: elapsed.clone(),
                    place: Vec::new(),
                    preview: member.detail.clone(),
                },
                end: None,
                expandable: false,
                actions: Vec::new(),
                thread: member.thread.clone(),
            };
            out.push(self.layout(parts, theme, cx).into_any_element());
            let below = member
                .thread
                .as_ref()
                .and_then(|id| self.overview.descendants.get(id));
            for descendant in below.into_iter().flatten() {
                out.extend(self.row(descendant, depth + 1 + descendant.depth, theme, cx));
            }
        }
    }

    fn actions(&self, row: &Row, theme: &Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut actions = Vec::new();
        if let Some(stop) = row.stop.clone().filter(|_| self.may_stop(cx)) {
            let key = row.key.clone();
            let busy = self.stopping.is_some();
            let label = if matches!(stop, Stop::Workflow { .. }) {
                t("Stop entire workflow")
            } else {
                t("Stop subagent")
            };
            actions.push(
                ghost_button(
                    SharedString::from(format!("subagent-stop-{key}")),
                    None,
                    None,
                    20.,
                    theme,
                )
                .child(div().size(dp(10.)).rounded(dp(2.)).bg(theme.destructive))
                .when(busy, |button| button.opacity(0.64))
                .tip(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.stop(key.clone(), &stop, cx);
                }))
                .into_any_element(),
            );
        }
        if let Some(thread) = row.thread.clone() {
            actions.push(
                ghost_button(
                    SharedString::from(format!("subagent-main-{}", row.key)),
                    Some("arrow-up-right"),
                    None,
                    20.,
                    theme,
                )
                .tip(t("Open in main view"))
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    cx.emit(OpenSubagent {
                        thread: thread.clone(),
                        intent: Intent::Main,
                    });
                }))
                .into_any_element(),
            );
        }
        actions
    }

    fn open_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (menu, _) = self.menu.as_ref()?;
        let (pick, hover, dismiss) = (cx.entity(), cx.entity(), cx.entity());
        Some(context_menu::render(
            menu,
            theme,
            move |id, _, cx| pick.update(cx, |this, cx| this.pick(id, cx)),
            move |target, _, cx| {
                hover.update(cx, |this, cx| {
                    if let Some((menu, _)) = this.menu.as_mut()
                        && menu.hover(target)
                    {
                        cx.notify();
                    }
                });
            },
            move |_, cx| {
                dismiss.update(cx, |this, cx| {
                    this.menu = None;
                    cx.notify();
                });
            },
        ))
    }
}

pub struct Header {
    pub glyph: AnyElement,
    pub line: AnyElement,
    pub stop: Option<AnyElement>,
}

/// What a row says about its subagent, wherever it shows.
struct Identity {
    title: String,
    account: Account,
    model: String,
    shell: Option<ThreadShell>,
}

/// What a thread's pending request asks of the user.
fn attention(shell: Option<&ThreadShell>) -> Option<&'static str> {
    match shell?.pending_runtime_request.as_ref()?.kind.as_str() {
        "user_input" => Some(t("Needs input")),
        "dynamic_tool_call" | "auth_refresh" => None,
        _ => Some(t("Needs approval")),
    }
}

struct Parts {
    key: String,
    depth: usize,
    /// A workflow step hangs off a rail; a nested subagent off an elbow.
    rail: bool,
    avatar: gpui_kit::Div,
    title: String,
    badges: Vec<AnyElement>,
    trailing: Vec<AnyElement>,
    meta: Vec<AnyElement>,
    updated: Option<String>,
    card: Card,
    end: Option<AnyElement>,
    expandable: bool,
    actions: Vec<AnyElement>,
    thread: Option<ThreadId>,
}

/// What the pointer resting on a row shows beside it (`SubagentTooltipContent`).
enum Card {
    Status(&'static str),
    Agent {
        account: Account,
        model: String,
        status: &'static str,
        elapsed: Option<String>,
        /// The project, branch or folder it works in, where that is not its parent's.
        place: Vec<(&'static str, String)>,
        preview: Option<String>,
    },
}

impl Card {
    fn render(self, title: String, theme: &Theme) -> gpui_kit::Div {
        let muted = theme.muted_foreground;
        let (account, model, status, elapsed, place, preview) = match self {
            Self::Status(label) => {
                let label = div()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(muted)
                    .child(label);
                return tip_box(title, theme)
                    .font_weight(FontWeight::MEDIUM)
                    .child(label);
            }
            Self::Agent {
                account,
                model,
                status,
                elapsed,
                place,
                preview,
            } => (account, model, status, elapsed, place, preview),
        };
        let mark = match &account.driver {
            // The card spells the account out: its mark only takes the account's colour.
            Some(driver) => div()
                .relative()
                .child(
                    div()
                        .opacity(0.6)
                        .child(driver_icon(driver, dp(12.), theme)),
                )
                .children(
                    (account.sign.as_ref())
                        .and_then(|sign| sign.accent)
                        .map(|accent| {
                            div()
                                .absolute()
                                .right_0()
                                .bottom_0()
                                .size(dp(8.))
                                .rounded_full()
                                .border_1()
                                .border_color(theme.card)
                                .bg(accent)
                        }),
                ),
            None => div().child(icon("bot", dp(12.), muted)),
        };
        let model = if model.is_empty() {
            t("Not reported").to_owned()
        } else {
            model
        };
        let model = match &account.sign {
            Some(sign) => format!("{model} · {}", sign.name),
            None => model,
        };
        let (glyph, ink) = match status {
            "completed" => ("check", dot_ink(status, theme)),
            "failed" => ("circle-x", theme.destructive),
            _ if is_active(status) => ("circle-dashed", info()),
            _ => ("circle-dashed", muted),
        };
        let mut word = status.to_owned();
        word[..1].make_ascii_uppercase();
        let mut lines = vec![
            thread_card_line(mark, model)
                .text_color(theme.foreground.opacity(0.75))
                .into_any_element(),
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ink)
                        .child(icon(glyph, dp(12.), ink))
                        .child(word),
                )
                .children(elapsed)
                .into_any_element(),
        ];
        let rest = place
            .into_iter()
            .chain(preview.map(|preview| ("terminal", preview)));
        lines.extend(rest.map(|(glyph, value)| {
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .child(icon(glyph, dp(12.), muted))
                .child(middle_truncate(value))
                .into_any_element()
        }));
        thread_card(title, lines, theme)
    }
}

/// `SubagentRowTrailing`: the status while it says something, then the time.
fn trailing(row: &Row, attention: Option<&'static str>, theme: &Theme) -> Vec<AnyElement> {
    status_line(row.status, row.active, attention, &row.timing, theme)
}

/// The status and elapsed time of a subagent, as its row and its tab's header show them.
pub fn status_line(
    status: &str,
    active: bool,
    attention: Option<&'static str>,
    timing: &Timing,
    theme: &Theme,
) -> Vec<AnyElement> {
    let failed = status == "failed";
    let elapsed = timing.label(crate::time::now_ms());
    let ink = if attention.is_some() || active {
        info()
    } else if failed {
        theme.destructive
    } else {
        theme.muted_foreground
    };
    let mut line = Vec::new();
    let telling = active || failed || attention.is_some();
    if telling || elapsed.is_none() {
        line.push(
            div()
                .text_color(ink)
                .when(attention.is_some(), |label| {
                    label.font_weight(FontWeight::MEDIUM)
                })
                .child(attention.unwrap_or_else(|| logic::status_label(status)))
                .into_any_element(),
        );
    }
    if let Some(elapsed) = elapsed {
        if telling {
            line.push(div().text_color(ink).child("\u{b7}").into_any_element());
        }
        line.push(
            div()
                .text_color(theme.muted_foreground)
                .child(elapsed)
                .into_any_element(),
        );
    }
    line
}

impl Render for Subagents {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        self.schedule_tick(cx);
        let root = div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.on_key(event, cx)))
            .flex()
            .flex_col()
            .size_full()
            .min_h_0();
        if self.overview.rows.is_empty() {
            return root
                .items_center()
                .justify_center()
                .gap_2()
                .p_6()
                .child(icon("bot", dp(24.), theme.muted_foreground.opacity(0.6)))
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(t("No subagents yet")),
                )
                .into_any_element();
        }
        let rows: Vec<AnyElement> = self
            .overview
            .rows
            .iter()
            .flat_map(|row| self.row(row, row.depth, &theme, cx))
            .collect();
        let count = self.overview.statuses.len();
        root.child(
            div()
                .group("subagents")
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .id("subagents-list")
                        .track_scroll(&self.scroll)
                        .size_full()
                        .overflow_y_scroll()
                        .p(dp(6.))
                        .children(rows),
                )
                .child(crate::ui::scrollbar(&self.scroll, "subagents", &theme)),
        )
        .child(
            div()
                .flex_none()
                .px(dp(10.))
                .py(dp(6.))
                .border_t_1()
                .border_color(theme.border.opacity(0.6))
                .text_size(dp(11.))
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .truncate()
                .child(format!(
                    "{} \u{b7} {}",
                    logic::summary(&self.overview.statuses),
                    crate::i18n::counted(count, "{n} subagent", "{n} subagents")
                )),
        )
        .children(self.open_menu(&theme, cx))
        .into_any_element()
    }
}
