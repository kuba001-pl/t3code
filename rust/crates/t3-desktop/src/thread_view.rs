//! The open thread: header, virtualized timeline, and the composer (`ChatView.tsx`,
//! `MessagesTimeline.tsx`).
//!
//! The timeline is GPUI's `list`: only rows near the viewport are laid out, heights are cached,
//! and an update splices just the rows whose items changed. The only timer is the one-second
//! "Working for" tick while a run is live; an idle thread draws no frames.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, ElementId, Entity, ExternalPaths, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, StyleRefinement, Styled, StyledText, Window, div, list, px,
};
use serde_json::Value;
use t3_client::t3_protocol::common::{ModelSelection, ThreadId};
use t3_client::t3_protocol::shell::ProjectShell;
use t3_client::t3_protocol::thread::{TurnItem, TurnItemBody};

use crate::chat_header::ChatHeader;
use crate::composer::Composer;
use crate::error_banner::Failure;
use crate::find::{Painting, ThreadFind, Within};
use crate::i18n::t;
use crate::prefs::chat_width;
use crate::prefs::mono_font;
use crate::prefs::{code_size, dp};
use crate::provider_banner::Trouble;
use crate::sent_message::Sender;
use crate::session::folder_check::MissingFolder;
use crate::session::handover::Handover;
use crate::session::rewind::Target;
use crate::session::{Selection, Session, ThreadModel};
use crate::theme::{TOPBAR_HEIGHT, Theme, radius, radius_2xl, radius_xl};
use crate::timeline::{Row, is_live};
use crate::ui::Tipped as _;
use crate::ui::{icon, theme};
use crate::work_log::{self, row::Place};
use crate::{ToggleRightPanel, time};

/// `text-sm leading-relaxed`.
fn body_line() -> gpui_kit::Pixels {
    dp(22.75)
}
/// The chat column's side gutter at `sm` and up (`--workspace-gutter`, 3rem).
fn gutter() -> gpui_kit::Pixels {
    dp(48.)
}

pub struct ThreadView {
    session: Entity<Session>,
    model: Entity<ThreadModel>,
    composer: Entity<Composer>,
    /// The breadcrumbs; none in a pane.
    pub header: Option<Entity<ChatHeader>>,
    /// The terminal drawer's state, for the header toggle (set by the workspace).
    pub terminal_open: bool,
    pub terminal_available: bool,
    /// The right panel is open: its own header carries the terminal and panel toggles.
    pub right_panel_open: bool,
    /// The thread details card is open.
    pub details_open: bool,
    /// The pointer is over the card's button, whose click toggles it.
    pub over_details_toggle: Rc<Cell<bool>>,
    /// What this view reads from the session; other session changes don't redraw it.
    seen: SessionView,
    /// The thread and its `facts` when it was last searched for prompts of scheduled tasks.
    tasks_at: (Option<ThreadId>, u64),
    /// The room a device floating over the chat takes.
    pub insets: crate::device_float::ChatInsets,
    /// The composer's height as last laid out, which the floating device avoids.
    pub composer_height: Rc<Cell<f32>>,
    /// The draft hero lane's last laid-out width (0 before the first layout).
    hero_width: Rc<Cell<f32>>,
    /// The triage command was just copied.
    triage_copied: Rc<Cell<bool>>,
    minimap: Entity<crate::minimap::Minimap>,
    pub find: Entity<ThreadFind>,
    /// Keeps the reply that is read aloud in view.
    follower: Entity<crate::read_aloud::Follower>,
    pub quotes: Entity<crate::citation::Quotes>,
    pub failures: crate::error_banner::State,
    pub troubles: crate::provider_banner::State,
    view: gpui_kit::WeakEntity<Self>,
}

/// The composer was laid out at another height.
pub struct ComposerResized;

impl gpui_kit::EventEmitter<ComposerResized> for ThreadView {}

/// The session state the thread view shows: the selection, its header and the approvals being
/// answered.
#[derive(PartialEq)]
struct SessionView {
    selection: Selection,
    project: Option<ProjectShell>,
    shell_title: Option<String>,
    failure: Option<Failure>,
    trouble: Option<Trouble>,
    missing: Option<MissingFolder>,
    handover: Option<Handover>,
    responding: HashSet<String>,
    rewinding: bool,
    triage: bool,
}

impl SessionView {
    fn of(session: &Session, cx: &App) -> Self {
        let (project_id, shell_title) = match &session.selection {
            Selection::Thread(id) => {
                let shell = session.shell.threads.get(id);
                (
                    shell.map(|thread| thread.project_id.clone()),
                    shell.map(|thread| thread.title.clone()),
                )
            }
            Selection::Draft {
                project: project_id,
                ..
            } => (Some(project_id.clone()), None),
            Selection::None => (None, None),
        };
        Self {
            failure: Failure::of(session),
            trouble: Trouble::of(session, cx),
            missing: session.missing_folder(),
            handover: session.handover(cx),
            selection: session.selection.clone(),
            project: project_id.and_then(|id| {
                session
                    .shell
                    .projects
                    .iter()
                    .find(|project| project.id == id)
                    .cloned()
            }),
            shell_title,
            responding: session.responding.clone(),
            rewinding: session.rewinding.is_some(),
            triage: session.triage_draft,
        }
    }
}

impl ThreadView {
    pub fn new(
        session: Entity<Session>,
        composer: Entity<Composer>,
        cx: &mut Context<Self>,
    ) -> Self {
        let model = session.read(cx).thread.clone();
        cx.observe(&model, |this, model, cx| {
            this.follow_tasks(&model, cx);
            cx.notify();
        })
        .detach();
        cx.observe(&session, |this, session, cx| {
            let seen = SessionView::of(session.read(cx), cx);
            if seen != this.seen {
                if seen.missing != this.seen.missing || seen.handover != this.seen.handover {
                    // Both stand under the last row.
                    this.model.update(cx, |model, _| model.resized_end());
                }
                this.seen = seen;
                cx.notify();
            }
        })
        .detach();
        let seen = SessionView::of(session.read(cx), cx);
        let minimap = cx.new(|cx| crate::minimap::Minimap::new(model.clone(), cx));
        let find = cx.new(|cx| ThreadFind::new(session.clone(), model.clone(), cx));
        cx.observe(&find, |_, _, cx| cx.notify()).detach();
        let follower = cx.new(|cx| crate::read_aloud::Follower::new(model.clone(), cx));
        cx.observe(&follower, |_, _, cx| cx.notify()).detach();
        let quotes = cx.new(|cx| {
            let (session, model) = (session.clone(), model.clone());
            crate::citation::Quotes::new(session, model, composer.clone(), cx)
        });
        cx.observe(&quotes, |_, _, cx| cx.notify()).detach();
        Self {
            session,
            model,
            composer,
            header: None,
            insets: crate::device_float::ChatInsets::default(),
            composer_height: Rc::default(),
            hero_width: Rc::default(),
            triage_copied: Rc::default(),
            minimap,
            find,
            follower,
            quotes,
            failures: crate::error_banner::State::default(),
            troubles: crate::provider_banner::State::default(),
            view: cx.entity().downgrade(),
            terminal_open: false,
            terminal_available: false,
            right_panel_open: false,
            details_open: false,
            over_details_toggle: Rc::default(),
            tasks_at: Default::default(),
            seen,
        }
    }

    pub fn session(&self) -> Entity<Session> {
        self.session.clone()
    }

    /// `ChatBannerLane`: what is wrong with the agent, then what went wrong here.
    fn banners(&self, theme: &Theme, cx: &Context<Self>) -> Option<gpui_kit::Div> {
        let trouble =
            (self.seen.trouble.as_ref()).and_then(|trouble| self.troubles.draw(trouble, theme, cx));
        let failure =
            (self.seen.failure.as_ref()).and_then(|failure| self.failures.draw(failure, theme, cx));
        let cards: Vec<_> = trouble.into_iter().chain(failure).collect();
        (!cards.is_empty()).then(|| {
            div()
                .absolute()
                .top_0()
                .left(px(self.insets.start))
                .right(px(self.insets.end))
                .flex()
                .flex_col()
                .children(cards.into_iter().map(crate::provider_banner::in_lane))
        })
    }

    /// Prompts of scheduled tasks go by the tasks' names.
    fn follow_tasks(&mut self, model: &Entity<ThreadModel>, cx: &mut Context<Self>) {
        let model = model.read(cx);
        let at = (model.thread_id.clone(), model.facts);
        if self.tasks_at == at {
            return;
        }
        let wanted = model
            .detail
            .as_ref()
            .is_some_and(crate::session::tasks::wanted);
        self.tasks_at = at;
        self.session.update(cx, |session, cx| {
            session.follow_tasks(wanted, cx);
            session.load_tool_server_icons(cx);
        });
    }

    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find.update(cx, |find, cx| find.open(window, cx));
    }

    pub fn find_at(
        &mut self,
        at: &crate::palette::FindAt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.find
            .update(cx, |find, cx| find.open_at(at, window, cx));
    }

    fn guest_indicator(&self, cx: &App) -> Option<AnyElement> {
        let Selection::Thread(id) = &self.session.read(cx).selection else {
            return None;
        };
        let detail = self.model.read(cx).detail.as_ref()?;
        let share = crate::guest_share::share(&detail.thread.extra)?;
        Some(crate::guest_share::indicator(
            id,
            share,
            &self.session,
            theme(cx),
        ))
    }

    /// The top bar: the breadcrumbs and the panel toggles.
    fn top_bar(&self, crumbs: &Entity<ChatHeader>, cx: &App) -> AnyElement {
        let theme = theme(cx);
        let hover = theme.accent;
        // `Toggle variant="ghost"`: foreground glyphs at 80% opacity, accent when pressed.
        let glyph = theme.foreground.opacity(0.8);
        let tool = |name: &'static str| {
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(dp(28.))
                .rounded(radius())
                .child(icon(name, dp(16.), glyph))
        };
        div()
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .h(TOPBAR_HEIGHT)
            .pl(crate::theme::gutter_start())
            .pr(dp(20.))
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .child(
                // The breadcrumbs stop short of the titlebar controls drawn over their right
                // padding (`pr-10` beside an open panel, else `pr-24`).
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .pr(dp(if self.right_panel_open { 40. } else { 96. }))
                    .gap(dp(12.))
                    .h_full()
                    .child(crumbs.clone())
                    .children(self.guest_indicator(cx)),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right(dp(13.))
                    .flex()
                    .items_center()
                    .gap_1()
                    .child({
                        let label = match crate::keybindings::shortcut(
                            "threadPanel.toggle",
                            "mod+shift+b",
                            cx,
                        ) {
                            Some(spec) => tr!(
                                "Toggle thread details ({shortcut})",
                                shortcut = crate::keybindings::label(&spec)
                            ),
                            None => t("Toggle thread details").to_owned(),
                        };
                        let over = self.over_details_toggle.clone();
                        tool("square-menu")
                            .id("toggle-thread-details")
                            .cursor_pointer()
                            .when(self.details_open, |button| button.bg(hover))
                            .hover(move |style| style.bg(hover))
                            .on_hover(move |hovered, _, _| over.set(*hovered))
                            .tip(label)
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(crate::ToggleThreadDetails), cx);
                            })
                    })
                    .when(!self.right_panel_open, |tools| {
                        tools.child({
                            // `Toggle variant="ghost" size="sm"`: pressed while the drawer is open.
                            let available = self.terminal_available;
                            let label = if available {
                                tr!(
                                    "Toggle terminal drawer ({shortcut})",
                                    shortcut = crate::terminal::drawer::shortcut_label("Mod+J")
                                )
                            } else {
                                t("Terminal drawer is unavailable").to_owned()
                            };
                            div()
                                .id("toggle-terminal")
                                .flex()
                                .items_center()
                                .justify_center()
                                .size(dp(28.))
                                .rounded(radius())
                                .when(self.terminal_open, |button| button.bg(hover))
                                .child(icon(
                                    "panel-bottom",
                                    dp(16.),
                                    if available {
                                        glyph
                                    } else {
                                        theme.muted_foreground
                                    },
                                ))
                                .when(available, |button| {
                                    button
                                        .cursor_pointer()
                                        .hover(move |style| style.bg(hover))
                                        .on_click(|_, window, cx| {
                                            window.dispatch_action(
                                                Box::new(crate::terminal::drawer::ToggleTerminal),
                                                cx,
                                            );
                                        })
                                })
                                .tip(label)
                        })
                    })
                    .when(!self.right_panel_open, |tools| {
                        tools.child(
                            tool("panel-right")
                                .id("toggle-right-panel")
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover))
                                .tip(crate::right_panel::toggle_label(cx))
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(ToggleRightPanel), cx);
                                    // Off the composer, so the launcher's keys work.
                                    window.blur(cx);
                                }),
                        )
                    }),
            )
            .into_any_element()
    }

    fn no_messages(&self, cx: &App) -> AnyElement {
        let theme = theme(cx);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(36.))
                    .mb_3()
                    .rounded(radius_xl())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.card)
                    .child(icon("message-square", dp(16.), theme.foreground)),
            )
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(t("No messages yet")),
            )
            .child(
                div()
                    .mt_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(t("Send a message to start the conversation.")),
            )
            .into_any_element()
    }

    /// `TriageDraftHero`'s line: the machine and its version, and the command for a terminal.
    fn triage_line(&self, row: gpui_kit::Div, theme: &Theme, cx: &App) -> gpui_kit::Div {
        let (machine, version) = self.session.read(cx).triage_machine();
        let foreground = theme.foreground;
        let copied = self.triage_copied.clone();
        let view = self.view.clone();
        row.gap(dp(6.))
            .child(
                div()
                    .id("triage-machine")
                    .flex()
                    .min_w_0()
                    .gap(dp(6.))
                    .text_color(theme.foreground)
                    .child(div().min_w_0().truncate().child(machine))
                    .children(version.map(|version| {
                        div()
                            .font_weight(FontWeight::NORMAL)
                            .text_color(theme.muted_foreground)
                            .child(version)
                    }))
                    .tip(
                        t("The agent reads T3 Code's logs and source here, and asks before it applies a fix or posts anything."),
                    ),
            )
            .child(div().text_color(theme.muted_foreground).child("·"))
            .child(
                div()
                    .id("triage-command")
                    .flex()
                    .items_baseline()
                    .gap(dp(4.))
                    .cursor_pointer()
                    .text_color(theme.muted_foreground)
                    .hover(move |style| style.text_color(foreground).underline())
                    .tip(t("Copy command, for a terminal"))
                    .map(|button| {
                        if copied.get() {
                            return button.child(t("Copied"));
                        }
                        button.child(tr!("or run{}", _ = "")).child(
                            div()
                                .font_family(mono_font())
                                .text_xs()
                                .child(crate::session::triage::CLI_COMMAND),
                        )
                    })
                    .on_click(move |_, _, cx| {
                        crate::session::triage::copy_command(cx);
                        let set = |value: bool, cx: &mut App| {
                            copied.set(value);
                            let _ = view.update(cx, |_, cx| cx.notify());
                        };
                        set(true, cx);
                        let (copied, view) = (copied.clone(), view.clone());
                        cx.spawn(async move |cx| {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(1500))
                                .await;
                            copied.set(false);
                            let _ = view.update(cx, |_, cx| cx.notify());
                        })
                        .detach();
                    }),
            )
    }

    /// `DraftHeroHeadline` above the composer. The overlay puts the composer's top at
    /// `max(0, 50% - 5rem)` and hangs the headline off it, so the subline doesn't move it.
    fn draft(
        &self,
        project: Option<&ProjectShell>,
        scratch_root: Option<&str>,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let theme = theme(cx);
        let name = project
            .map(|project| crate::project_groups::shown_name(project, self.session.read(cx), cx));
        // `DraftHeroProjectHeading`: one line at `lg` when it fits the lane, else the question
        // and, under it, the project name at text-base.
        let viewport = window.viewport_size().width;
        let sidebar = crate::theme::sidebar_room(window);
        // The lane's laid-out width once known (a right panel narrows it), else the estimate.
        let column = match self.hero_width.get() {
            width if width > 0. => px(width),
            _ => viewport - sidebar,
        };
        let lane = (column - gutter() * 2.).min(chat_width());
        // The gap stands in for the space before the name.
        let sentence = tr!("What should we build in {project}?", project = "\u{0}");
        let (before, after) = sentence.split_once('\u{0}').unwrap_or((&sentence, ""));
        let (before, after) = (before.trim().to_owned(), after.trim_end().to_owned());
        let heading_width = name.as_ref().map(|name| {
            let mut font = crate::prefs::font(crate::prefs::ui_font());
            font.features = crate::prefs::tight();
            let medium = gpui_kit::Font {
                weight: FontWeight::MEDIUM,
                ..font.clone()
            };
            let width =
                |text: &str, font| f32::from(crate::ui::font_width(text, font, dp(30.), window));
            width(&before, font.clone())
                + f32::from(dp(8.))
                + width(name, medium)
                + width(&after, font)
        });
        let inline =
            viewport >= px(1024.) && heading_width.is_none_or(|width| width <= f32::from(lane));
        let headline_size = if viewport >= px(640.) {
            dp(30.)
        } else {
            dp(24.)
        };
        let is_scratch = project
            .zip(scratch_root)
            .is_some_and(|(project, root)| same_path(&project.workspace_root, root));
        let headline = div()
            .flex()
            .justify_center()
            .text_size(headline_size)
            .line_height(dp(36.))
            .font_features(crate::prefs::tight())
            .text_color(theme.foreground);
        let triage = is_scratch && self.seen.triage;
        let headline = if triage {
            headline.child(t("What went wrong?"))
        } else if is_scratch {
            headline.child(t("What should we work on?"))
        } else if !inline {
            headline
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .w_full()
                        .text_center()
                        .child(t("What should we build?")),
                )
                .children(name.map(|name| {
                    div()
                        .w_full()
                        .text_center()
                        .text_base()
                        .font_features(crate::prefs::font_features(&[]))
                        .line_height(dp(24.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(name)
                }))
        } else {
            headline
                .whitespace_nowrap()
                .child(before)
                .children(
                    name.map(|name| div().ml(dp(8.)).font_weight(FontWeight::MEDIUM).child(name)),
                )
                .child(after)
        };
        let subline = scratch_root.map(|_| {
            let row = div()
                .mt_2()
                .flex()
                .h(dp(24.))
                .w_full()
                .items_center()
                .justify_center()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM);
            if triage {
                return self.triage_line(row, theme, cx);
            }
            if is_scratch {
                return row.text_color(theme.foreground).child(t("No project"));
            }
            let session = self.session.clone();
            let foreground = theme.foreground;
            row.child(
                div()
                    .id("draft-start-scratch")
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(move |style| style.text_color(foreground).underline())
                    .child(t("or start without a project"))
                    .on_click(move |_, _, cx| {
                        session.update(cx, Session::start_scratch);
                    }),
            )
        });
        let session = self.session.read(cx);
        let group = session
            .draft_group
            .as_ref()
            .filter(|_| session.thread_groups())
            .map(|group| {
                div()
                    .mt_2()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(dp(6.))
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.muted_foreground)
                    .child(icon("list-tree", dp(16.), theme.muted_foreground))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(tr!("In group {name}", name = group.name)),
                    )
            });
        let measured = self.hero_width.clone();
        let view = self.view.clone();
        let hero = content_lane(
            div()
                .flex()
                .flex_col()
                .pb(dp(if crate::composer::has_stash(cx) {
                    0.
                } else {
                    16.
                }))
                .child(headline)
                .children(subline)
                .children(group),
        );
        // The chat column's width (a right panel narrows it); only a change in the fit repaints.
        let probe = gpui_kit::canvas(
            move |bounds, window, cx| {
                let width = f32::from(bounds.size.width);
                let lane =
                    |column: f32| (column - f32::from(gutter()) * 2.).min(f32::from(chat_width()));
                let fits = |column: f32| heading_width.is_none_or(|w| w <= lane(column));
                let before = measured.replace(width);
                // A notify mid-draw is dropped; the next turn of the loop takes it.
                if before <= 0. || fits(before) != fits(width) {
                    let view = view.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = view.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .pl(px(self.insets.start))
            .pr(px(self.insets.end))
            .child(div().flex_shrink_0().h(gpui_kit::relative(0.5)))
            .child(
                div()
                    .relative()
                    .mt(dp(-80.))
                    .child(probe)
                    .child(
                        div()
                            .absolute()
                            .bottom_full()
                            .left_0()
                            .right_0()
                            .child(hero),
                    )
                    .child(self.composer.clone()),
            )
            .into_any_element()
    }

    /// The chat canvas under the header, inset beside a floating device, and the composer.
    /// The chat takes files dropped anywhere below its header (`WorkspaceFileDropOverlay`).
    fn drop_target(&self, body: AnyElement, theme: &Theme) -> gpui_kit::Div {
        const GROUP: &str = "chat-files";
        let composer = self.composer.clone();
        div()
            .group(GROUP)
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .on_drop(move |paths: &ExternalPaths, window, cx| {
                let paths = paths.paths().to_vec();
                composer.update(cx, |composer, cx| {
                    composer.attach_paths(paths, window, cx);
                    composer.focus(window, cx);
                });
            })
            .child(body)
            .child(
                div()
                    .absolute()
                    .inset_2()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(radius_2xl())
                    .border_2()
                    .border_dashed()
                    .border_color(theme.primary.opacity(0.6))
                    .bg(theme.primary.opacity(0.035))
                    .invisible()
                    // GPUI applies a group's drag style only to an element with a hitbox, which
                    // a cursor gives it.
                    .cursor_default()
                    .group_drag_over::<ExternalPaths>(GROUP, Styled::visible)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded_full()
                            .border_1()
                            .border_color(theme.primary.opacity(0.25))
                            .bg(theme.background.opacity(0.95))
                            .px_4()
                            .py(dp(10.))
                            .text_sm()
                            .line_height(dp(20.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .shadow_lg()
                            .map(crate::ui::css_blur)
                            .child(icon("paperclip", dp(16.), theme.primary))
                            .child(t("Drop files to attach")),
                    ),
            )
    }

    fn canvas(&self, body: AnyElement, cx: &App) -> AnyElement {
        let measured = self.composer_height.clone();
        let view = self.view.clone();
        let list = self.model.read(cx).list.clone();
        let (start, end) = (self.insets.start, self.insets.end);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .pl(px(start))
            .pr(px(end))
            // The timeline scrolls from the lane's insets too.
            .when(start > 0. || end > 0., |canvas| {
                canvas.on_scroll(move |event, window, cx| {
                    let bounds = list.viewport_bounds();
                    let x = event.position.x;
                    if x < bounds.left() || x > bounds.right() {
                        list.scroll_by(-event.delta.pixel_delta(window.line_height()).y);
                        window.refresh();
                        cx.stop_propagation();
                    }
                })
            })
            .child(body)
            .child(
                div()
                    .relative()
                    .flex_none()
                    .child(self.composer.clone())
                    .child(
                        gpui_kit::canvas(
                            move |bounds, window, cx| {
                                let height = f32::from(bounds.size.height);
                                if measured.replace(height) != height {
                                    let view = view.clone();
                                    window.defer(cx, move |_, cx| {
                                        let _ = view.update(cx, |_, cx| cx.emit(ComposerResized));
                                    });
                                }
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    ),
            )
            .into_any_element()
    }

    pub fn set_insets(&mut self, insets: crate::device_float::ChatInsets, cx: &mut Context<Self>) {
        self.insets = insets;
        let list = &self.model.read(cx).list;
        if let Some(last) = list.item_count().checked_sub(1) {
            list.remeasure_items(last..last + 1);
        }
        cx.notify();
    }

    fn timeline(&self, model: &ThreadModel, window: &Window, cx: &App) -> AnyElement {
        let model_entity = self.model.clone();
        let session = self.session.clone();
        // A missing folder is an error too, though its notice stands at the end.
        let seen = &self.seen;
        let has_banner = seen.missing.is_some()
            || (seen.trouble.as_ref()).is_some_and(|trouble| self.troubles.shows(trouble))
            || (seen.failure.as_ref()).is_some_and(|failure| self.failures.shows(failure));
        let room = Room {
            // `topFadeEnabled`
            above: if has_banner { 16. } else { 24. },
            below: (self.insets.bottom - self.composer_height.get()).max(0.),
        };
        let painting = self.find.read(cx).painting();
        let follower = self.follower.clone();
        let quotes = self.quotes.clone();
        div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                list(model.list.clone(), move |ix, window, cx| {
                    render_row(
                        ix,
                        &model_entity,
                        &session,
                        painting.as_ref(),
                        (&follower, &quotes),
                        room,
                        window,
                        cx,
                    )
                })
                .size_full(),
            )
            .child(crate::read_aloud::scroll_watch(&self.follower))
            .child(crate::citation::Quotes::pointer_watch(&self.quotes))
            .child(crate::ui::top_fade(theme(cx).background))
            .children(crate::minimap::scroll_to_end(&self.model, theme(cx), cx))
            .children(crate::citation::Quotes::toolbar(
                &self.quotes,
                theme(cx),
                window,
                cx,
            ))
            .into_any_element()
    }
}

/// `NoProjectsHero`: "What should we work on?" with an Add project button that opens the
/// palette's Add project view, and "Start without a project" while the server offers scratch.
fn no_projects_hero(session: &Entity<Session>, scratch: bool, theme: &Theme) -> AnyElement {
    let add_session = session.clone();
    let scratch_session = session.clone();
    let hover = theme.primary_hover;
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .p(dp(48.))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .w_full()
                .max_w(dp(512.))
                .px_8()
                .py_12()
                .text_center()
                .child(
                    div()
                        .text_3xl()
                        .line_height(dp(36.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(t("What should we work on?")),
                )
                .child(
                    div()
                        .mt_1()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(if scratch {
                            t("Add a project, or start without one.")
                        } else {
                            t("Add a project to start your first thread.")
                        }),
                )
                .child(
                    div()
                        .mt_6()
                        .flex()
                        .justify_center()
                        .gap_2()
                        .child(
                            div()
                                .id("hero-add-project")
                                .flex()
                                .items_center()
                                .gap(dp(6.))
                                .h(dp(28.))
                                .px(dp(9.))
                                .rounded(radius())
                                .border_1()
                                .border_color(theme.primary)
                                .bg(theme.primary)
                                .text_color(theme.primary_foreground)
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .cursor_pointer()
                                .hover(move |style| style.bg(hover))
                                .child(icon("plus", dp(16.), theme.primary_foreground))
                                .child(t("Add project"))
                                .on_click(move |_, _, cx| {
                                    add_session.update(cx, |_, cx| {
                                        cx.emit(crate::session::OpenAddProject);
                                    });
                                }),
                        )
                        .when(scratch, |row| {
                            row.child(
                                crate::settings::widgets::outline_button(
                                    "hero-start-scratch",
                                    Some("message-square-dashed"),
                                    t("Start without a project"),
                                    false,
                                    theme,
                                )
                                .on_click(move |_, _, cx| {
                                    scratch_session.update(cx, Session::start_scratch);
                                }),
                            )
                        }),
                ),
        )
        .into_any_element()
}

impl Render for ThreadView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let session = self.session.read(cx);
        let model = self.model.read(cx);
        let project = |project_id: &str| {
            session
                .shell
                .projects
                .iter()
                .find(|project| project.id == project_id)
        };
        let root = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            // A chat beside the thread finds in itself while the keyboard is in it.
            .on_action(cx.listener(|this, _: &crate::FindInThread, window, cx| {
                this.open_find(window, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::CiteSelection, window, cx| {
                this.quotes.update(cx, |quotes, cx| quotes.cite(window, cx));
            }));
        let top_bar = (self.header.as_ref()).map(|crumbs| self.top_bar(crumbs, cx));
        match (&session.selection, &model.detail) {
            (Selection::None, _) if session.shell.projects.is_empty() && !session.is_loading() => {
                root.child(no_projects_hero(
                    &self.session,
                    session.scratch_root().is_some(),
                    &theme,
                ))
            }
            (Selection::None, _) => root.children(top_bar).child(self.no_messages(cx)),
            (
                Selection::Draft {
                    project: project_id,
                    ..
                },
                _,
            ) => root.children(top_bar).child(
                self.drop_target(
                    self.draft(project(project_id), session.scratch_root(), window, cx),
                    &theme,
                )
                .children(self.banners(&theme, cx)),
            ),
            (Selection::Thread(_), Some(detail)) => {
                let body = if model.rows().is_empty() {
                    match origin_divider(&detail.thread, &self.session, &theme, cx) {
                        Some(origin) => content_lane(div().pt_2().child(origin))
                            .flex_1()
                            .into_any_element(),
                        None => self.no_messages(cx),
                    }
                } else {
                    crate::read_aloud::Follower::watch(&self.follower, window, cx);
                    crate::citation::Quotes::watch(&self.quotes, window, cx);
                    self.timeline(self.model.read(cx), window, cx)
                };
                root.children(top_bar)
                    .child(
                        self.drop_target(self.canvas(body, cx), &theme)
                            .children(self.banners(&theme, cx))
                            .when(self.find.read(cx).is_open(), |canvas| {
                                canvas.child(
                                    div()
                                        .absolute()
                                        .top_3()
                                        .right_3()
                                        .left_3()
                                        .flex()
                                        .justify_end()
                                        .child(
                                            div()
                                                .w_full()
                                                .max_w(dp(crate::thread_details::WIDTH))
                                                .child(self.find.clone()),
                                        ),
                                )
                            }),
                    )
                    .child(self.minimap.clone())
            }
            (Selection::Thread(_), None) => root.children(top_bar).child(
                self.canvas(
                    div()
                        .flex_1()
                        .children(model.error.clone().map(|error| {
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(error)
                        }))
                        .into_any_element(),
                    cx,
                ),
            ),
        }
    }
}

/// `findProjectByPath` for one root: trailing separators don't count.
fn same_path(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// Centers `child` in the chat column (`.chat-content-lane`, 46rem, 3rem gutters).
pub fn content_lane(child: impl IntoElement) -> gpui_kit::Div {
    div()
        .flex()
        .w_full()
        .justify_center()
        .px(gutter())
        .child(div().w_full().max_w(chat_width()).child(child))
}

/// The room before the first row, and after the last one for a device floating over it.
#[derive(Clone, Copy)]
struct Room {
    above: f32,
    below: f32,
}

#[allow(clippy::too_many_arguments)]
fn render_row(
    ix: usize,
    model: &Entity<ThreadModel>,
    session: &Entity<Session>,
    painting: Option<&Rc<Painting>>,
    marking: Marking<'_>,
    room: Room,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = theme(cx).clone();
    let model_entity = model.clone();
    let text = message_text(ix, model.read(cx), session.read(cx)).map(|text| {
        let id = text.id.clone();
        text.view(id, painting, marking, &theme, window, cx)
    });
    let place = Place {
        row: ix,
        model: model.clone(),
        session: session.clone(),
        theme: theme.clone(),
    };
    let drawn = model.read(cx).rows().get(ix).cloned();
    let plan = drawn.as_ref().and_then(|row| {
        let Row::Plan { item, open } = row else {
            return None;
        };
        let item = model.read(cx).detail.as_ref()?.rows[*item].item.clone();
        let card = crate::plan_card::render(&item, *open, painting, &place, window, cx);
        Some(div().px_1().py_0p5().child(card).into_any_element())
    });
    let fold = drawn.as_ref().and_then(|row| {
        let Row::Fold {
            key,
            label,
            sent,
            expanded,
            ..
        } = row
        else {
            return None;
        };
        Some(fold_row(key, label, sent, *expanded, &place, window, cx))
    });
    let is_working = matches!(drawn, Some(Row::Working { .. }));
    let preparing = (is_working && model.read(cx).prepares_worktree())
        .then(|| crate::worktree_setup::preparing_label(&theme, window, cx).into_any_element())
        .or_else(|| {
            let Some(Row::Working { started_at }) = &drawn else {
                return None;
            };
            let compacts = compacts(model.read(cx).detail.as_ref()?);
            compacts.then(|| compacting_label(started_at.as_deref(), &theme, window, cx))
        });
    let chip = is_working
        .then(|| crate::worktree_setup::chip(model, session, &theme, window, cx))
        .flatten();
    let setup = crate::worktree_setup::under(ix, model, session, &theme, window, cx);
    // The setup says what goes on.
    let hushed = matches!(drawn, Some(Row::Thinking { group: None, .. }))
        && (model.read(cx).setup_speaks() || model.read(cx).prepares_worktree());
    let drawn = drawn.filter(|_| !hushed);
    let work = drawn.and_then(|row| work_log::row::render(&row, &place, window, cx));
    let now = {
        let state = model.read(cx);
        let detail = state.detail.as_ref();
        detail
            .filter(|_| ix + 1 == state.rows().len())
            .map(|detail| {
                let end = crate::thread_end::End {
                    detail,
                    model,
                    session,
                    theme: &theme,
                };
                let missing = crate::missing_folder::draw(session, &theme, cx);
                (end.now(cx), (end.queue(cx), missing))
            })
    };
    let (now, last) = now.unzip();
    let (queued, missing) = last.unwrap_or_default();
    let now = now
        .map(|now| now.draw(&theme, window, cx))
        .unwrap_or_default();
    let model = model.read(cx);
    let (Some(detail), Some(row)) = (&model.detail, model.rows().get(ix)) else {
        return div().into_any_element();
    };
    let (content, bottom): (AnyElement, gpui_kit::Pixels) = match row {
        Row::User(item) => {
            let message = &detail.rows[*item].item;
            let place = crate::sent_message::place(detail, model.rows(), ix);
            let content = user_message(
                message,
                text,
                (crate::session::rewind::turn_count(detail, *item), place),
                &model_entity,
                session,
                &theme,
                cx,
            );
            (
                div()
                    .children(context_change(message, session, &theme, cx))
                    .child(content)
                    .into_any_element(),
                dp(if place.before { 4. } else { 16. }),
            )
        }
        Row::Assistant(item) => {
            // Only a finished run's last reply carries the (hover) footer row, unless work that
            // follows it has the footer under it.
            let item_ref = &detail.rows[*item].item;
            let terminal = !is_live(item_ref, detail)
                && !model.rows()[ix + 1..]
                    .iter()
                    .take_while(|row| !matches!(row, Row::User(_)))
                    .any(|row| matches!(row, Row::Assistant(_) | Row::Meta(_)));
            (
                assistant_message(item_ref, text, terminal, session, &theme, cx),
                dp(if terminal { 16. } else { 8. }),
            )
        }
        Row::Working { started_at } => {
            model.working_drawn.set(true);
            let elapsed = started_at
                .as_deref()
                .and_then(time::parse_iso_ms)
                .map(|started| time::now_ms() - started);
            let label = match elapsed {
                _ if preparing.is_some() => preparing.unwrap_or_else(|| div().into_any_element()),
                Some(elapsed) => {
                    StyledText::new(tr!("Working for {}", _ = time::format_timer(elapsed)))
                        .into_any_element()
                }
                None => t("Working...").into_any_element(),
            };
            (
                div()
                    .pt_1()
                    .pb_2()
                    .border_b_1()
                    .border_color(theme.border.opacity(0.6))
                    .child(
                        crate::prefs::tabular(div())
                            .flex()
                            .items_center()
                            .h(dp(24.))
                            .px_1()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(label)
                            .children(chip),
                    )
                    .into_any_element(),
                dp(6.),
            )
        }
        Row::Fold { .. } => (fold.unwrap_or_else(|| div().into_any_element()), dp(6.)),
        Row::Event(item) => {
            let divider = event_divider(&detail.rows[*item].item, session, &theme, cx);
            (
                divider.unwrap_or_else(div).into_any_element(),
                px(
                    if work_log::kind(&detail.rows[*item].item) == "compaction" {
                        16.
                    } else {
                        8.
                    },
                ),
            )
        }
        Row::Plan { .. } => (plan.unwrap_or_else(|| div().into_any_element()), dp(16.)),
        Row::Entry { .. }
        | Row::Group { .. }
        | Row::Live { .. }
        | Row::Thinking { .. }
        | Row::Images { .. }
        | Row::App(_)
        | Row::Attempt { .. }
        | Row::Subagents { .. } => (
            work.unwrap_or_else(|| div().into_any_element()),
            px(match (model.rows().get(ix + 1), row) {
                (Some(next), _) if is_work_log(next) && is_work_log(row) => 0.,
                (
                    _,
                    Row::Group { group, .. }
                    | Row::Live { group, .. }
                    | Row::Thinking {
                        group: Some(group), ..
                    },
                ) if group.open => 4.,
                _ => 8.,
            }),
        ),
        Row::Approval(item) => (
            crate::approval::Card::of(&detail.rows[*item].item, detail, session)
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            dp(16.),
        ),
        Row::Meta(item) => (
            crate::message_footer::assistant(&detail.rows[*item].item, session, &theme, cx)
                .mx_1()
                .mt_0p5()
                .into_any_element(),
            dp(16.),
        ),
        Row::Created(item) => (
            created_thread(&detail.rows[*item].item, session, &theme),
            dp(8.),
        ),
        Row::Interrupted(item) => {
            let item = &detail.rows[*item].item;
            let reason = match &item.body {
                TurnItemBody::Other(fields) => fields
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                _ => None,
            };
            let line = work_line(
                "circle-stop",
                t("Run interrupted").into(),
                reason,
                theme.foreground.opacity(0.8),
                &theme,
            );
            let retry = work_log::retryable(item, detail).map(|run| {
                let button = work_log::row::retry_button(run, session, &theme);
                div().ml(dp(30.)).pb_1().flex().child(button)
            });
            (
                div().child(line).children(retry).into_any_element(),
                dp(16.),
            )
        }
    };
    // `TimelineListFooter`: the last row ends 24px above the composer.
    let last = ix + 1 == model.rows().len();
    let (status, waiting) = if last {
        let share = crate::guest_share::share(&detail.thread.extra);
        (
            status_line(&detail.thread.id, session, &theme, cx),
            share.and_then(|share| {
                crate::guest_share::pending(&detail.thread.id, share, session, &theme)
            }),
        )
    } else {
        (None, None)
    };
    let next = session.read(cx);
    let handover = (next.handover(cx).filter(|_| last))
        .map(|change| content_lane(pending_handoff(&change, next, &theme)));
    let after = After {
        handover,
        now,
        status,
        waiting,
        queued,
        missing,
    };
    let end = if last { px(24. + room.below) } else { px(0.) };
    let origin = (ix == 0)
        .then(|| origin_divider(&detail.thread, session, &theme, cx))
        .flatten();
    let lane = match origin {
        Some(origin) => content_lane(div().pt_2().child(origin).child(content)),
        None => content_lane(content).when(ix == 0, |lane| lane.pt(dp(room.above))),
    };
    let setup = setup.map(|card| content_lane(card).pb_2());
    div()
        .child(lane.pb(bottom))
        .children(setup)
        .child(after.draw())
        .pb(end)
        .into_any_element()
}

/// `timelineFooter`: what the thread is doing now, its status, a guest's messages waiting for an
/// answer, then the queued ones.
#[derive(Default)]
struct After {
    handover: Option<gpui_kit::Div>,
    now: Vec<AnyElement>,
    status: Option<gpui_kit::Div>,
    waiting: Option<AnyElement>,
    queued: Option<AnyElement>,
    /// The thread's folder is gone.
    missing: Option<AnyElement>,
}

impl After {
    fn draw(self) -> gpui_kit::Div {
        div()
            .children(self.handover)
            .children(self.now)
            .children(self.status)
            .children(self.waiting)
            .children(self.queued)
            .children(self.missing)
    }
}

/// `timelineRowIsWorkLog`: rows without space between them.
fn is_work_log(row: &Row) -> bool {
    matches!(
        row,
        Row::Entry { .. }
            | Row::Group { .. }
            | Row::Live { .. }
            | Row::Thinking { .. }
            | Row::Approval(_)
    )
}

/// What opening a thread's origin does.
type OpenOrigin = Box<dyn Fn(&mut Session, &mut Context<Session>)>;

/// `TimelineSystemDivider` over the first row: the thread this side chat or subagent came from,
/// or the workflow run it is a step of (`parentThreadLink`).
fn origin_divider(
    thread: &t3_client::t3_protocol::thread::AppThread,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> Option<gpui_kit::Div> {
    let (label, glyph, detail, action, open): (_, _, _, _, Option<OpenOrigin>) = {
        let session = session.read(cx);
        let shell = session.shell.threads.get(&thread.id);
        let side_chat = shell.is_some_and(t3_client::t3_protocol::shell::ThreadShell::is_side_chat);
        let parent = shell
            .filter(|shell| {
                side_chat || shell.lineage.relationship_to_parent.as_deref() == Some("subagent")
            })
            .and_then(|shell| shell.lineage.parent_thread_id.clone());
        if let Some(parent) = parent {
            let title = session.shell.threads.get(&parent).map_or_else(
                || t("Parent thread").to_owned(),
                |parent| parent.title.clone(),
            );
            let (label, glyph) = if side_chat {
                (t("Context from"), "messages-square")
            } else {
                (t("Subagent of"), "bot")
            };
            // In a side chat's pane the parent is the view around it.
            let open = (!(side_chat && session.is_hosted())).then(|| {
                Box::new(move |session: &mut Session, cx: &mut Context<Session>| {
                    session.select_thread(parent.clone(), cx);
                }) as OpenOrigin
            });
            (label, glyph, title, t("Open parent thread"), open)
        } else {
            let run = thread.extra.get("workflowRun")?;
            let run_id = run["runId"].as_str()?.to_owned();
            let detail = format!("{} · {}", run["workflow"].as_str()?, run["step"].as_str()?);
            let open: OpenOrigin =
                Box::new(move |session, cx| session.show_workflow_run(run_id.clone(), cx));
            (
                t("Step of the workflow run"),
                "bot",
                detail,
                t("Open run"),
                Some(open),
            )
        }
    };
    let session = session.clone();
    let detail = div()
        .min_w_0()
        .max_w(dp(320.))
        .truncate()
        .opacity(0.7)
        .child(format!("·\u{a0}{detail}"));
    let open = open.map(|open| {
        let run: Box<dyn Fn(&mut App)> =
            Box::new(move |cx| session.update(cx, |session, cx| open(session, cx)));
        (action, run)
    });
    let pill = divider_pill(
        "thread-origin".into(),
        Some(glyph),
        label.into(),
        open,
        theme,
    );
    Some(system_divider(pill.child(detail), theme))
}

/// A divider's tooltip and what a click on it opens.
type DividerLink = (&'static str, Box<dyn Fn(&mut App)>);

/// The label of a [`system_divider`], a button where it opens something.
fn divider_pill(
    id: ElementId,
    glyph: Option<&str>,
    label: SharedString,
    open: Option<DividerLink>,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (hover, ink) = (theme.accent, theme.foreground);
    div()
        .id(id)
        .flex()
        .min_w_0()
        .items_center()
        .gap(dp(6.))
        .px_2()
        .py_1()
        .rounded_full()
        .when_some(open, |pill, (action, open)| {
            pill.px(dp(10.))
                .border_1()
                .border_color(theme.border.opacity(0.7))
                .bg(theme.background)
                .cursor_pointer()
                .hover(move |style| style.bg(hover).text_color(ink))
                .tip(action)
                .on_click(move |_, _, cx| open(cx))
        })
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(dp(6.))
                .font_weight(FontWeight::MEDIUM)
                .children(glyph.map(|glyph| icon(glyph, dp(12.), theme.muted_foreground)))
                .child(label),
        )
}

/// `TimelineSystemDivider`: `label` in the middle of a rule.
fn system_divider(label: impl IntoElement, theme: &Theme) -> gpui_kit::Div {
    let rule = || div().flex_1().h(px(1.)).bg(theme.border.opacity(0.7));
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_2()
        .py_2()
        .text_size(dp(11.))
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(rule())
        .child(label)
        .child(rule())
}

/// `HandoffEndpoint`: a provider's mark and the model.
fn handoff_endpoint(
    session: &Session,
    instance: &str,
    model: Option<&str>,
    theme: &Theme,
) -> gpui_kit::Div {
    let providers = &session.providers;
    let provider = providers
        .iter()
        .find(|provider| provider.instance_id == instance);
    let driver = provider.map_or(instance, |provider| provider.driver.as_str());
    let known = provider
        .zip(model)
        .and_then(|(provider, model)| provider.models.iter().find(|m| m.slug == model));
    let label = match (known, model) {
        (Some(known), _) => {
            crate::model_name::trigger_name(&known.name, known.short_name.as_deref(), driver)
        }
        (None, Some(model)) => model.to_owned(),
        (None, None) => provider
            .and_then(|provider| provider.display_name.clone())
            .unwrap_or_else(|| instance.to_owned()),
    };
    let sign = crate::ui::Sign::of(session, instance);
    let opacity = if sign.is_some() { 0.6 } else { 1. };
    let badge = crate::ui::Badge {
        reach: 3.,
        height: 12.,
        edge: theme.background,
    };
    let glyph = crate::ui::driver_icon(driver, dp(14.), theme);
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap(dp(6.))
        .child(crate::ui::signed(
            glyph,
            sign.as_ref(),
            opacity,
            badge,
            theme,
        ))
        .child(
            div()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .when_some(crate::ui::driver_ink(driver, theme), Styled::text_color)
                .child(label),
        )
}

fn handoff_detail(from: Vec<gpui_kit::Div>, to: gpui_kit::Div, theme: &Theme) -> gpui_kit::Div {
    let arrow = (!from.is_empty()).then(|| icon("arrow-right", dp(12.), theme.muted_foreground));
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap(dp(6.))
        .opacity(0.7)
        .children(from)
        .children(arrow)
        .child(to)
}

/// The hand-off the next message makes (`HandoffRow pending`).
fn pending_handoff(change: &Handover, session: &Session, theme: &Theme) -> gpui_kit::Div {
    let endpoint = |model: &ModelSelection| {
        handoff_endpoint(session, &model.instance_id, Some(&model.model), theme)
    };
    let detail = handoff_detail(vec![endpoint(&change.from)], endpoint(&change.to), theme);
    let label = t("Context handoff pending").into();
    let id = "pending-handoff".into();
    let pill = divider_pill(id, Some("arrow-right-left"), label, None, theme).child(detail);
    system_divider(pill, theme)
}

/// Where the thread's context came from another session or thread: `HandoffRow` and the fork row.
fn event_divider(
    item: &TurnItem,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> Option<gpui_kit::Div> {
    let TurnItemBody::Other(fields) = &item.body else {
        return None;
    };
    let id = ElementId::from(SharedString::from(format!("divider-{}", item.base.id)));
    if item.body.type_name() == "fork" {
        let source = fields.get("source")?;
        let from_run = source["type"] == "run";
        let (label, action, thread) = if from_run {
            (
                t("Forked from conversation"),
                t("Open source conversation"),
                source["threadId"].as_str()?,
            )
        } else {
            (
                t("Conversation fork"),
                t("Open fork"),
                fields.get("targetThreadId")?.as_str()?,
            )
        };
        let (session, thread) = (session.clone(), thread.to_owned());
        let open: Box<dyn Fn(&mut App)> = Box::new(move |cx| {
            session.update(cx, |session, cx| session.select_thread(thread.clone(), cx));
        });
        let pill = divider_pill(
            id,
            Some("git-fork"),
            label.into(),
            Some((action, open)),
            theme,
        );
        return Some(system_divider(pill, theme));
    }
    if item.body.type_name() == "compaction" {
        return Some(compaction_divider(item, theme));
    }
    if item.body.type_name() != "handoff" {
        return None;
    }
    let session = session.read(cx);
    let endpoint =
        |instance: &str, model: Option<&str>| handoff_endpoint(session, instance, model, theme);
    let from: Vec<_> = match fields.get("fromModelSelections").and_then(Value::as_array) {
        Some(sources) if !sources.is_empty() => sources
            .iter()
            .filter_map(|source| {
                Some(endpoint(
                    source["instanceId"].as_str()?,
                    source["model"].as_str(),
                ))
            })
            .collect(),
        _ => fields
            .get("fromProviderInstanceIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|instance| Some(endpoint(instance.as_str()?, None)))
            .collect(),
    };
    let to = endpoint(
        fields.get("toProviderInstanceId")?.as_str()?,
        fields.get("toModel").and_then(Value::as_str),
    );
    let detail = handoff_detail(from, to, theme);
    let label = t("Context handoff").into();
    let pill = divider_pill(id, Some("arrow-right-left"), label, None, theme).child(detail);
    let failed = item.base.status == t3_client::t3_protocol::thread::ItemStatus::Failed;
    Some(system_divider(pill, theme).when(failed, |row| row.text_color(theme.destructive)))
}

/// `isThreadMoveMessage`: the message a move started the thread with.
fn starts_moved(message_id: &str) -> bool {
    let import = message_id
        .strip_prefix("thread:import:")
        .and_then(|rest| rest.strip_suffix(":continue"));
    import.is_some_and(|id| {
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// `ThreadMovedRow`: where a thread from another machine picks up.
fn moved_divider(
    item: &TurnItem,
    from: Option<&str>,
    session: &Session,
    theme: &Theme,
) -> gpui_kit::Div {
    let to = session.machine_of_thread(&item.base.thread_id);
    let from = from.and_then(|id| session.machine_by_id(id));
    let arrives = from.is_none_or(|from| from.key != to.key);
    let endpoint = |machine: &crate::session::Machine| {
        div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(dp(6.))
            .child(icon(machine.icon(), dp(12.), theme.muted_foreground))
            .child(
                div()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(machine.environment_label().to_owned()),
            )
    };
    let label = if from.is_some() && !arrives {
        t("Thread moved from")
    } else {
        t("Thread moved")
    };
    let detail = div()
        .flex()
        .min_w_0()
        .items_center()
        .gap(dp(6.))
        .opacity(0.7)
        .child(from.map_or_else(|| div().child(t("from another machine")), endpoint))
        .when(arrives, |line| {
            line.child(icon("arrow-right", dp(12.), theme.muted_foreground))
                .child(endpoint(to))
        });
    let id = SharedString::from(format!("moved-{}", item.base.id));
    let pill = divider_pill(id.into(), Some("monitor-up"), label.into(), None, theme);
    system_divider(pill.child(detail), theme)
}

/// `ContextCompactionTimelineRow`: "Context compacted 120k → 20k tokens" in the middle of a rule.
fn compaction_divider(item: &TurnItem, theme: &Theme) -> gpui_kit::Div {
    use t3_client::t3_protocol::thread::ItemStatus;

    let fields = work_log::fields(item);
    let failed = item.base.status == ItemStatus::Failed;
    let count = |name: &str| {
        let count = fields.get(name).and_then(Value::as_f64)?;
        Some(crate::usage::format_tokens(count))
    };
    let label = match item.base.status {
        ItemStatus::Failed => t("Context compaction failed"),
        ItemStatus::Cancelled | ItemStatus::Interrupted => t("Context compaction stopped"),
        ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting => t("Compacting context"),
        ItemStatus::Completed | ItemStatus::Idle => t("Context compacted"),
    };
    let counts = (item.base.status != ItemStatus::Running)
        .then(|| count("beforeTokenCount").zip(count("afterTokenCount")))
        .flatten();
    let ink = if failed {
        theme.destructive
    } else {
        theme.muted_foreground
    };
    let line = if failed {
        theme.destructive.opacity(0.3)
    } else {
        theme.border.opacity(0.7)
    };
    let rule = || div().flex_1().h(px(1.)).bg(line);
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_3()
        .py_1()
        .text_xs()
        .line_height(dp(16.))
        .text_color(ink)
        .child(rule())
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(dp(6.))
                .child(icon(
                    if failed { "circle-alert" } else { "minimize-2" },
                    dp(12.),
                    ink,
                ))
                .child(div().flex_none().child(match &counts {
                    Some((before, _)) if !failed => format!("{} {before}", t("Context compacted")),
                    _ => label.to_owned(),
                }))
                .when_some(counts.filter(|_| !failed), |line, (_, after)| {
                    line.child(icon("arrow-right", dp(12.), ink))
                        .child(tr!("{used} tokens", used = after))
                })
                .children(
                    work_log::text(item, "summary")
                        .filter(|_| failed)
                        .map(|reason| {
                            div()
                                .min_w_0()
                                .opacity(0.8)
                                .child(format!("\u{b7} {reason}"))
                        }),
                ),
        )
        .child(rule())
}

/// Above a user message: that it started a fresh session (`FreshSessionRow`), or changed the
/// thread's model or effort (`ModelSwitchRow`).
fn context_change(
    item: &TurnItem,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> Option<gpui_kit::Div> {
    let TurnItemBody::UserMessage { extra, .. } = &item.body else {
        return None;
    };
    let fresh = extra.get("freshContext") == Some(&Value::Bool(true));
    let switch = extra
        .get("modelSwitch")
        .and_then(|change| crate::composer::model_switch(change, &session.read(cx).providers));
    if !fresh && switch.is_none() {
        return None;
    }
    let divider = |glyph: Option<&str>, label: String| {
        let id = SharedString::from(format!("context-change-{}", item.base.id));
        let pill = divider_pill(id.into(), glyph, label.into(), None, theme);
        system_divider(pill, theme)
    };
    Some(
        div()
            .when(fresh, |rows| {
                rows.child(divider(Some("eraser"), t("New session").into()))
            })
            .children(switch.map(|change| divider(None, change))),
    )
}

/// `ThreadStatusLine`: the open thread is snoozed or settled, with the way back.
fn status_line(
    thread_id: &ThreadId,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> Option<gpui_kit::Div> {
    let thread = session.read(cx).shell.threads.get(thread_id)?;
    let now = time::now_ms();
    let snoozed = crate::snooze::effective(thread, now);
    let (glyph, label, action) = if snoozed {
        let until = crate::snooze::snoozed_until(thread)?;
        let label = if until == crate::snooze::INDEFINITE {
            t("Snoozed").to_owned()
        } else {
            let left = crate::snooze::wake_label(until, now);
            tr!("Snoozed, {remaining} left", remaining = left)
        };
        ("alarm-clock", label, t("Wake now"))
    } else if crate::thread_list::is_settled(thread) {
        let label = match &thread.settled_at {
            Some(at) => tr!("Settled {time}", time = time::relative_ago(at, now / 1000)),
            None => crate::i18n::meaning(0x8a93_e58d_6891_b837, "Settled").to_owned(),
        };
        ("circle-check", label, t("Un-settle"))
    } else {
        return None;
    };
    let session = session.clone();
    let thread_id = thread_id.clone();
    let back = crate::ui::inline_button("thread-status-action", action, theme).on_click(
        move |_, _, cx| {
            session.update(cx, |session, cx| {
                if snoozed {
                    session.unsnooze(thread_id.clone(), cx);
                } else {
                    session.unsettle(thread_id.clone(), cx);
                }
            });
        },
    );
    Some(content_lane(
        div()
            .flex()
            .items_center()
            .gap_1p5()
            .px_1()
            .pb_2()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(icon(glyph, dp(14.), theme.muted_foreground))
            .child(div().min_w_0().truncate().child(label))
            .child("·")
            .child(back),
    ))
}

/// What a message row draws as markdown.
/// Whether the live run compacts its conversation right now.
fn compacts(detail: &t3_client::store::ThreadDetail) -> bool {
    detail.activity_run().is_some_and(|run| {
        let own = detail.rows.iter().rev().map(|row| &row.item);
        own.take_while(|item| item.base.run_id.as_deref() == Some(run.id.as_str()))
            .any(|item| {
                work_log::kind(item) == "compaction"
                    && work_log::phase(item) == work_log::Phase::Running
            })
    })
}

/// `CompactingLabel`.
fn compacting_label(
    started_at: Option<&str>,
    theme: &Theme,
    window: &Window,
    cx: &mut App,
) -> AnyElement {
    let label = match started_at.and_then(time::parse_iso_ms) {
        Some(started) => {
            let elapsed = time::format_timer(time::now_ms() - started);
            tr!("Compacting for {}", _ = elapsed)
        }
        None => t("Compacting…").to_owned(),
    };
    let (label, light) = crate::shine::label(
        label,
        (crate::shine::Kind::Line, 18.),
        theme.muted_foreground,
        theme.foreground,
        window,
        cx,
    );
    let ink = light.map_or(theme.muted_foreground, |light| {
        light.ink(f32::from(dp(6.)), theme.muted_foreground, theme.foreground)
    });
    div()
        .flex()
        .items_center()
        .gap(dp(6.))
        .child(icon("minimize-2", dp(12.), ink))
        .child(label)
        .into_any_element()
}

/// `V2LifecycleRow` with `resourceSummary`: a thread the turn started, under its answer.
fn created_thread(item: &TurnItem, session: &Entity<Session>, theme: &Theme) -> AnyElement {
    let title = work_log::text(item, "title").filter(|title| !title.is_empty());
    let target = work_log::text(item, "targetThreadId").map(ThreadId::from);
    let session = session.clone();
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_3()
        .rounded(radius())
        .border_1()
        .border_color(theme.border.opacity(0.6))
        .p_3()
        .child(
            div()
                .flex()
                .flex_none()
                .size(dp(36.))
                .items_center()
                .justify_center()
                .rounded(radius())
                .bg(theme.muted.opacity(0.6))
                .child(icon("message-square", dp(16.), theme.secondary_label)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .child(title.unwrap_or(t("Created thread")).to_owned()),
        )
        .children(target.map(|target| {
            crate::settings::widgets::outline_button(
                ElementId::from(SharedString::from(format!("created-{target}"))),
                None,
                t("Open chat"),
                true,
                theme,
            )
            .on_click(move |_, _, cx| {
                session.update(cx, |session, cx| session.select_thread(target.clone(), cx));
            })
        }))
        .into_any_element()
}

/// What marks passages of a reply: reading it aloud, and quoting it.
type Marking<'a> = (
    &'a Entity<crate::read_aloud::Follower>,
    &'a Entity<crate::citation::Quotes>,
);

/// Whose reply a text is.
struct Origin {
    thread: String,
    item: String,
    message: String,
    is_read: bool,
}

struct MessageText {
    origin: Option<Origin>,
    id: SharedString,
    entry: String,
    markdown: SharedString,
    sent: bool,
    /// What read aloud calls a finished reply.
    reply: Option<SharedString>,
}

/// The stored text names the guest for the agent; people see the guest's own words.
fn sent_text<'a>(text: &'a str, extra: &'a t3_client::t3_protocol::serde_util::Extra) -> &'a str {
    let guest = extra
        .get("context")
        .and_then(|context| context.get("guest"));
    let text = guest
        .and_then(|guest| guest["text"].as_str())
        .unwrap_or(text);
    if text == crate::attachments::BOOTSTRAP_PROMPT {
        ""
    } else {
        text
    }
}

fn message_text(ix: usize, model: &ThreadModel, session: &Session) -> Option<MessageText> {
    let detail = model.detail.as_ref()?;
    let (Row::User(item) | Row::Assistant(item)) = model.rows().get(ix)? else {
        return None;
    };
    let item = &detail.rows[*item].item;
    let entry = crate::find::entry_id(item).to_owned();
    match &item.body {
        TurnItemBody::UserMessage { text, extra, .. } => {
            let text = sent_text(text, extra);
            let reply = crate::reply::split(text, extra.get("context"));
            let text = reply.as_ref().map_or(text, |(_, rest)| rest.as_str());
            (!text.is_empty() && text != crate::attachments::BOOTSTRAP_PROMPT).then(|| {
                MessageText {
                    id: format!("user-{}", item.base.id).into(),
                    entry,
                    markdown: crate::codex_directives::prepare(&crate::chips::message_markdown(
                        text, session,
                    ))
                    .into_owned()
                    .into(),
                    sent: true,
                    reply: None,
                    origin: None,
                }
            })
        }
        TurnItemBody::AssistantMessage {
            text, message_id, ..
        } => Some(MessageText {
            origin: Some(Origin {
                thread: item.base.thread_id.clone(),
                item: item.base.id.clone(),
                message: message_id.clone(),
                is_read: item.base.status != t3_client::t3_protocol::thread::ItemStatus::Running
                    && !text.trim().is_empty(),
            }),
            id: item.base.id.clone().into(),
            entry,
            markdown: crate::codex_directives::prepare(&crate::callouts::insights(text))
                .into_owned()
                .into(),
            sent: false,
            reply: Some(crate::read_aloud::reply_id(
                session.current,
                &item.base.thread_id,
                &item.base.id,
            )),
        }),
        _ => None,
    }
}

impl MessageText {
    fn view(
        self,
        id: SharedString,
        painting: Option<&Rc<Painting>>,
        (follower, quotes): Marking<'_>,
        theme: &Theme,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let reply = self.reply.clone();
        let marks = reply
            .as_ref()
            .and_then(|reply| follower.read(cx).marks(reply, cx));
        let (state, message) = crate::find::message_text(
            &id,
            &self.markdown,
            &self.entry,
            0,
            painting,
            marks.as_ref(),
            |state, cx| {
                let (reply, origin) = reply.as_ref().zip(self.origin.as_ref())?;
                let from = (&*origin.thread, &*origin.item, &*origin.message);
                quotes.update(cx, |quotes, cx| {
                    quotes.draw(reply, state, from, origin.is_read, theme, cx)
                })
            },
            window,
            cx,
        );
        let view = dress(gpui_kit::base::TextView::new(&state), &self.markdown, theme);
        // `.user-message-markdown ol`
        let view = view.when(self.sent, |view| {
            view.style(chat_markdown_style(theme).with_decimal_lists())
        });
        let view = view
            .image_source(|url| {
                crate::pictures::Source::address(url).map_or_else(
                    || gpui_kit::ImageSource::from(url.clone()),
                    crate::pictures::image_source,
                )
            })
            .on_link_click(|url, event, _, cx| crate::file_link::follow(url, event, cx));
        let view = if self.sent {
            view.markdown_extensions(crate::code_block::message_extensions())
        } else {
            view.markdown_extensions(crate::code_block::extensions())
                .table_actions(crate::table_copy::actions)
        };
        let drawn = Within::new(message, view).into_any_element();
        match reply {
            Some(reply) if marks.is_some() => {
                crate::read_aloud::on_page(follower, reply, &state, drawn, cx)
            }
            _ => drawn,
        }
    }
}

fn user_message(
    item: &TurnItem,
    markdown: Option<AnyElement>,
    // The turn "Edit from here" goes back to, and how the prompt joins its neighbours.
    (rewind, place): (Option<u64>, crate::sent_message::Place),
    model: &Entity<ThreadModel>,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let TurnItemBody::UserMessage {
        text,
        attachments,
        extra,
        message_id,
        ..
    } = &item.body
    else {
        return div().into_any_element();
    };
    if let Some(sender) = extra
        .get("linkedSender")
        .filter(|_| starts_moved(message_id))
    {
        let from = sender["environmentId"].as_str();
        return moved_divider(item, from, session.read(cx), theme).into_any_element();
    }
    let guest = extra
        .get("context")
        .and_then(|context| context.get("guest"))
        .filter(|guest| guest.is_object());
    let text = sent_text(text, extra);
    let reply = crate::reply::split(text, extra.get("context"));
    let sent = text;
    let (record, text) = match &reply {
        Some((record, rest)) if rest == crate::attachments::BOOTSTRAP_PROMPT => (Some(record), ""),
        Some((record, rest)) => (Some(record), rest.as_str()),
        None => (None, text),
    };
    let rewind = rewind.map(|turn_count| Target {
        thread: item.base.thread_id.clone(),
        item: item.base.id.clone(),
        turn_count,
    });
    let marker = crate::sent_message::steer_marker(item, place, theme);
    let from = crate::sent_message::sender(item);
    if matches!(from, Sender::Agent | Sender::Automation) {
        let (bubble, open, opens) =
            crate::sent_message::folded(item, markdown, model, session, theme, cx);
        let footer = crate::message_footer::user(item, sent, rewind, session, theme, cx);
        return div()
            .group(crate::message_footer::GROUP)
            .flex()
            .flex_col()
            .items_end()
            .gap_1()
            .children(marker)
            .child(bubble)
            .when(open, |column| {
                column.child(crate::message_footer::led_by(opens, footer))
            })
            .into_any_element();
    }
    let attached = crate::sent_attachments::SentAttachments::new(attachments);
    let inside = guest.is_some();
    let above = !inside && (attached.has_media() || attached.has_files());
    let context = extra.get("context");
    let only_sounds = !inside && record.is_none() && attached.only_sounds(text, context);
    let bubble = !only_sounds
        && (!above
            || record.is_some()
            || attached.has_sounds()
            || !attached.stand_alone(text, context));
    let footer = crate::message_footer::user(item, sent, rewind, session, theme, cx);
    let surface = if inside {
        crate::guest_share::surface(theme)
    } else {
        theme.message_surface
    };
    // Between prompts there is no line for it: it stands to the left of the bubble.
    let (beside, under) = if place.before && bubble {
        (Some(footer), None)
    } else {
        (None, Some(footer))
    };
    let fold = crate::sent_attachments::fold_key(&item.base.id);
    let files_open = model.read(cx).expanded.contains(&fold);
    div()
        .group(crate::message_footer::GROUP)
        .flex()
        .flex_col()
        .items_end()
        .gap_1()
        .when(from == Sender::App, |column| {
            column.child(crate::sent_message::app_line(theme))
        })
        .children(guest.map(|guest| {
            crate::guest_share::message_name(guest["name"].as_str().unwrap_or(t("Guest")), theme)
        }))
        .children(marker)
        .when(above && attached.has_media(), |column| {
            column.child(
                div()
                    .flex()
                    .justify_end()
                    .max_w(gpui_kit::relative(0.8))
                    .child(attached.media(bubble || attached.has_files(), theme)),
            )
        })
        .when(above && attached.has_files(), |column| {
            column.child(
                attached
                    .cards(&item.base.id, bubble, model, files_open, theme)
                    .max_w(gpui_kit::relative(0.8)),
            )
        })
        .when(only_sounds, |column| {
            column.child(attached.sounds(crate::preview::audio::Place::Bubble, cx))
        })
        .when(bubble, |column| {
            column.child(
                div()
                    .relative()
                    .children(beside.map(|footer| {
                        div()
                            .absolute()
                            .right(gpui_kit::relative(1.))
                            .top(gpui_kit::relative(0.5))
                            .mt(dp(-12.))
                            .mr_2()
                            .child(footer.flex_none())
                    }))
                    .max_w(gpui_kit::relative(0.8))
                    .rounded(radius_2xl())
                    .when(above || place.after, |bubble| bubble.rounded_tr(dp(6.)))
                    .when(place.before, |bubble| bubble.rounded_br(dp(6.)))
                    .bg(surface)
                    .p_3()
                    .text_sm()
                    .line_height(body_line())
                    .text_color(theme.foreground)
                    .when(inside, |bubble| bubble.child(attached.inline(theme)))
                    .when(attached.has_sounds(), |bubble| {
                        let place = crate::preview::audio::Place::Message;
                        bubble.child(attached.sounds(place, cx).mb_2())
                    })
                    .children(record.map(|record| {
                        crate::reply::card(
                            format!("reply-{}", item.base.id).into(),
                            record,
                            text.is_empty(),
                            session,
                            theme,
                        )
                    }))
                    .children(markdown.map(|markdown| {
                        let surface = theme.background.blend(surface);
                        crate::sent_message::body(item, text, markdown, surface, model, theme, cx)
                    })),
            )
        })
        .children(under)
        .into_any_element()
}

/// `.chat-markdown blockquote`: `border-inline-start: 2px solid color-mix(currentcolor 35%)` and
/// `color: inherit` (the kit's quotes are muted).
pub fn blockquote_style(theme: &Theme) -> StyleRefinement {
    let ink = reading_ink(theme);
    StyleRefinement::default()
        .border_color(ink.opacity(0.35))
        .text_color(ink)
}

/// `.chat-markdown` block margins: `p, ul, ol, pre, table { margin: 0.65rem 0 }` and
/// `h1..h6 { margin: 1.25rem 0 0.5rem }`, collapsing. The text view only puts gaps below blocks,
/// so a heading's 20px top margin becomes the paragraph gap above it plus this.
pub const PARAGRAPH_GAP: f32 = 10.4;
const HEADING_TOP: f32 = 20. - PARAGRAPH_GAP;

/// Whether `text` opens with an ATX heading, whose top margin `.chat-markdown > :first-child`
/// drops.
fn starts_with_heading(text: &str) -> bool {
    let line = text.trim_start_matches(['\n', '\r']);
    let indent = line.len() - line.trim_start_matches(' ').len();
    let hashes = line[indent..].len() - line[indent..].trim_start_matches('#').len();
    indent < 4
        && (1..=6).contains(&hashes)
        && line[indent + hashes..]
            .chars()
            .next()
            .is_none_or(|c| c == ' ' || c == '\t' || c == '\n')
}

/// `ChatMarkdown`: the chat's markdown view (assistant and user messages, file previews, issue
/// bodies) with its typography, inline code and quotes. Callers add extensions and actions.
pub fn chat_markdown(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    theme: &Theme,
) -> gpui_kit::base::TextView {
    let text = crate::codex_directives::prepare(&text.into()).into_owned();
    let text = SharedString::from(text);
    dress(
        gpui_kit::base::TextView::markdown(id, text.clone()),
        &text,
        theme,
    )
}

pub fn dress(
    view: gpui_kit::base::TextView,
    text: &str,
    theme: &Theme,
) -> gpui_kit::base::TextView {
    let first_heading = starts_with_heading(text);
    view.style(chat_markdown_style(theme))
        .inline_code_style(inline_code_style(theme))
        .blockquote_style(blockquote_style(theme))
        .when(first_heading, |view| view.mt(dp(-HEADING_TOP)))
        .text_color(reading_ink(theme))
        // Hides the tables' outer 12px, so their rules end with the text column.
        .overflow_x_hidden()
}

/// `ChatMarkdown` typography: 14px body with 10.4px paragraph gaps, semibold headings at
/// `line-height: 1.3`, borderless tables with a semibold header, 13px code blocks. Built on
/// the colours `Theme::apply` gives the component theme, as the kit's own text view is.
pub fn chat_markdown_style(theme: &Theme) -> gpui_kit::base::TextViewStyle {
    // Cells pad 12px on both sides but the web's first and last columns sit flush with the text
    // column (`th:first-child { padding-left: 0 }`): the table hangs 12px out on each side.
    let mut table = StyleRefinement::default()
        .bg(gpui_kit::transparent_black())
        .w_auto()
        .ml(dp(-12.))
        .mr(dp(-12.));
    table.border_widths.top = Some(px(0.).into());
    // Every body row has a rule, the last one included (`tbody td { border-bottom }`).
    table.border_widths.bottom = Some(px(1.).into());
    table.border_color = Some(table_rule(theme));
    table.border_widths.left = Some(px(0.).into());
    table.border_widths.right = Some(px(0.).into());
    // Header cells pad 8.8px vertically, body cells 7.2px.
    let table_head = StyleRefinement::default()
        .py(dp(1.6))
        .bg(gpui_kit::transparent_black())
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(reading_ink(theme));
    // No column rules: the web draws only row rules.
    // The kit sets tables a step smaller than the body; the web keeps them at 14px.
    let table_cell = StyleRefinement::default()
        // `vertical-align: top`.
        .justify_start()
        .py(dp(7.2))
        .text_size(dp(14.))
        .border_color(gpui_kit::transparent_black());
    let code_block = StyleRefinement::default()
        .bg(theme.code_background)
        .px(dp(14.4))
        .py(dp(12.8))
        .text_size(code_size())
        .line_height(code_size() * 1.375)
        .font_family(mono_font());
    let heading_color = theme.foreground;
    let muted = theme.muted_foreground;
    gpui_kit::base::TextViewStyle::default()
        .with_foreground(theme.foreground)
        .with_muted_foreground(theme.muted_foreground)
        .with_link(theme.info_foreground)
        .with_link_hover(theme.info_foreground)
        .with_dotted_links()
        .with_selection(crate::theme::selection(theme.is_dark()))
        .with_code_background(theme.code_background)
        .with_border(table_rule(theme))
        .with_inline_code(gpui_kit::HighlightStyle {
            background_color: Some(theme.accent),
            ..Default::default()
        })
        .with_paragraph_gap(gpui_kit::rems(PARAGRAPH_GAP / 16.))
        .with_heading(move |level| {
            let size = match level {
                1 => 20.,
                2 => 18.,
                3 => 16.,
                _ => 14.,
            };
            StyleRefinement::default()
                .text_size(dp(size))
                .line_height(gpui_kit::relative(1.3))
                .pt(dp(HEADING_TOP))
                .pb(dp(PARAGRAPH_GAP))
                .text_color(if level >= 6 { muted } else { heading_color })
        })
        .with_code_block(code_block)
        .with_list_style(
            StyleRefinement::default()
                .text_color(reading_ink(theme))
                // `::marker` in the browser's own style sheet.
                .font_features(crate::prefs::font_features(&[("tnum", 1)])),
        )
        .with_table(table)
        .with_table_head(table_head)
        .with_table_cell(table_cell)
        .with_dark(theme.is_dark())
}

/// `text-foreground/[calc(90%+var(--appearance-contrast-boost)/10)]`.
fn reading_ink(theme: &Theme) -> gpui_kit::Hsla {
    theme
        .foreground
        .opacity(0.9 + crate::prefs::contrast_boost() / 10.)
}

/// `color-mix(in srgb, var(--contrast-border) 60%, transparent)`; the text view draws its row
/// rules in the component theme's `border`, which `theme.rs` sets to this.
pub fn table_rule(theme: &Theme) -> gpui_kit::Hsla {
    theme.border.opacity(0.6)
}

pub fn inline_code_style(theme: &Theme) -> StyleRefinement {
    StyleRefinement::default()
        .bg(theme.foreground.opacity(0.1))
        .rounded(dp(4.))
        // `padding: 0.1em 0.35em` inside a clear 1px border the fill lies under.
        .px(dp(4.165) + px(1.))
        .py(px(2.19))
        .text_size(dp(11.9))
        .font_family(mono_font())
}

fn assistant_message(
    item: &TurnItem,
    markdown: Option<AnyElement>,
    terminal: bool,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    // A table keeps its margin at either end of a message, where other blocks drop theirs. So do
    // the paragraphs of a quote and of a callout, whose margins go through it.
    let margin = |line: Option<&str>| match line.map(str::trim_start) {
        Some(line) if line.starts_with(['|', '>']) || crate::callouts::bounds(line) => {
            PARAGRAPH_GAP
        }
        _ => 0.,
    };
    let (above, below) = match &item.body {
        TurnItemBody::AssistantMessage { text, .. } => {
            let text = text.trim();
            (
                margin(text.lines().next()),
                margin(text.lines().next_back()),
            )
        }
        _ => (0., 0.),
    };
    div()
        .group(crate::message_footer::GROUP)
        .px_1()
        .pt(dp(2. + above))
        .pb(dp(if terminal { 2. } else { 2. + below }))
        .text_sm()
        .line_height(body_line())
        .text_color(reading_ink(theme))
        .children(markdown)
        .when(terminal, |message| {
            message.child(
                crate::message_footer::assistant(item, session, theme, cx)
                    .mt(dp(below.max(6.)))
                    .opacity(0.)
                    .group_hover(crate::message_footer::GROUP, |style| style.opacity(1.)),
            )
        })
        .into_any_element()
}

/// A work-log line (`chat/WorkLog.tsx`): 24px icon slot, label, muted detail.
fn work_line(
    icon_name: &'static str,
    label: String,
    detail: Option<String>,
    color: gpui_kit::Hsla,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(dp(6.))
        .min_h(dp(24.))
        .py(dp(2.))
        .px(dp(2.))
        .text_sm()
        .line_height(body_line())
        .child(
            div()
                .flex()
                .flex_none()
                .w(dp(24.))
                .justify_center()
                .child(icon(icon_name, dp(16.), theme.icon_muted)),
        )
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().min_w_0().truncate().text_color(color).child(label))
                .children(detail.filter(|d| !d.is_empty()).map(|detail| {
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color.opacity(0.7))
                        .child(detail)
                })),
        )
        .into_any_element()
}

/// `TurnFoldTimelineRow`: a settled turn's work, on the same rule as the live "Working for" row.
fn fold_row(
    key: &str,
    label: &str,
    sent: &str,
    is_open: bool,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = &place.theme;
    let id = SharedString::from(key.to_owned());
    let (is_hovered, hover) = work_log::row::hovered(&id, window, cx);
    let button = SharedString::from(format!("{key}/button"));
    let group = button.clone();
    let foreground = theme.foreground;
    let ring = work_log::row::ring(theme);
    let (model, key) = (place.model.clone(), key.to_owned());
    let chevron = if is_open {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let line = div()
        .id(id)
        .flex()
        .items_center()
        .pt_1()
        .pb_2()
        .pr(dp(2.))
        .border_b_1()
        .border_color(theme.border.opacity(0.6))
        .child(
            crate::prefs::tabular(div())
                .id(ElementId::from(button))
                .group(group.clone())
                .flex()
                .items_center()
                .gap_1()
                .px_1()
                .h(body_line())
                .rounded(dp(6.))
                .text_sm()
                .line_height(body_line())
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .hover(move |style| style.text_color(foreground))
                .tab_index(0)
                .focus_visible(move |style| style.shadow(vec![ring]))
                .child(label.to_owned())
                .child(
                    icon(chevron, dp(14.), theme.muted_foreground)
                        .group_hover(group, move |style| style.text_color(foreground)),
                )
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| model.toggle(key.clone(), cx));
                }),
        )
        .child(div().flex_1())
        .children(is_hovered.then(|| work_log::row::timestamp(sent, theme)));
    work_log::row::track(line, hover).into_any_element()
}
