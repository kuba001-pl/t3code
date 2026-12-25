//! The panel's tab strip (`RightPanelTabs.tsx`): the tabs, their right-click menu, shift-selection,
//! drag reordering, renaming the Device tab, and the arrows that scroll an overflowing strip.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, DragMoveEvent, Entity, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement,
    Pixels, Point, ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, canvas,
    div, point, px,
};

use super::{PanelState, RightPanel, Surface};
use crate::context_menu::{self, Item, KeyOutcome, MenuState};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::ghost_button;
use crate::subagents::logic;
use crate::theme::{INFO, Theme};
use crate::ui::{Tipped, icon};

/// `TAB_SCROLL_EDGE_TOLERANCE`.
const EDGE: f32 = 1.;

/// How the tabs overflow the strip, from its last layout.
#[derive(Clone, Copy, Default, PartialEq)]
struct Overflow {
    left: bool,
    right: bool,
    any: bool,
}

#[derive(Default)]
pub(super) struct Strip {
    scroll: ScrollHandle,
    overflow: Rc<Cell<Overflow>>,
    /// The tab last scrolled into view.
    shown: Option<Surface>,
}

struct DragTab(Surface);

impl RightPanel {
    /// The shift-selected tabs, while the selection's first tab is still the active one.
    pub(super) fn selected(&self, state: &PanelState) -> Vec<Surface> {
        let at = |surface: &Surface| state.surfaces.iter().position(|s| s == surface);
        let Some((anchor, end)) = &self.selection else {
            return Vec::new();
        };
        match (at(anchor), at(end)) {
            (Some(from), Some(to)) if state.active.as_ref() == Some(anchor) => {
                state.surfaces[from.min(to)..=from.max(to)].to_vec()
            }
            _ => Vec::new(),
        }
    }

    /// `handleDragEnd`, applied while dragging: a tab moves past another once the pointer has
    /// crossed that one's middle.
    fn drag_tab(&mut self, dragged: &Surface, over: &Surface, right: bool, cx: &mut Context<Self>) {
        let Some(state) = self.state(cx) else {
            return;
        };
        let selected = self.selected(state);
        let moving = if selected.contains(dragged) {
            selected
        } else {
            vec![dragged.clone()]
        };
        let at = |surface: &Surface| state.surfaces.iter().position(|s| s == surface);
        let (Some(from), Some(to)) = (at(&moving[0]), at(over)) else {
            return;
        };
        if !moving.contains(over) && right == (from < to) {
            self.update_state(cx, |state| state.move_tabs(&moving, over));
        }
    }

    /// The Subagents tab's dot (`subagentsTabStatus`).
    fn subagents_dot(&self, theme: &Theme, cx: &App) -> Option<Hsla> {
        let thread = self.server_thread(cx)?;
        let session = self.session.read(cx);
        let below = logic::descendants(&thread.id, session.shell.threads.values());
        if below.iter().any(|shell| logic::asks(shell)) {
            return Some(gpui_kit::rgb(INFO).into());
        }
        let detail = session.thread.read(cx).detail.as_ref();
        let detail = detail.filter(|detail| detail.thread.id == thread.id);
        let running = super::background_subagents(thread)
            || below.iter().any(|shell| logic::shell_active(shell))
            || detail.is_some_and(|detail| logic::any_active(&detail.runs, &detail.subagents));
        running.then_some(theme.muted_foreground)
    }

    fn rename_device(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self
            .state(cx)
            .and_then(|state| state.device_title.clone())
            .or_else(|| {
                self.device
                    .read(cx)
                    .tab_title(cx)
                    .map(|title| title.to_string())
            })
            .unwrap_or_else(|| t("Device").to_owned());
        let input = cx.new(|cx| InputState::new(window, cx).default_value(title));
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur)
                && this.renaming.take().is_some()
            {
                let title = input.read(cx).value().trim().to_owned();
                this.update_state(cx, |state| {
                    state.device_title = (!title.is_empty()).then_some(title);
                });
            }
        })
        .detach();
        self.renaming = Some(input);
        cx.notify();
    }

    fn rename_field(
        &self,
        input: &Entity<InputState>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .w(dp(96.))
            .px_1()
            .rounded(dp(4.))
            .border_1()
            .border_color(theme.ring)
            .bg(theme.background)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.renaming = None;
                    cx.notify();
                }
            }))
            .child(
                Input::new(input)
                    .appearance(false)
                    .px_0()
                    .h(dp(16.))
                    .text_xs(),
            )
            .into_any_element()
    }

    fn open_tab_menu(
        &mut self,
        surface: Surface,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = self.state(cx) else {
            return;
        };
        let Some(index) = state.surfaces.iter().position(|s| *s == surface) else {
            return;
        };
        let count = state.surfaces.len();
        let mut items = Vec::new();
        match &surface {
            Surface::Thread(_) => items.push(Item::new("main", t("Open in main view"))),
            Surface::Device => items.push(Item::new("rename", t("Rename"))),
            Surface::File(_) => {
                if state.preview.as_ref() == Some(&surface) {
                    items.push(Item::new("keep", t("Keep open")));
                }
                items.push(Item::new("copy", t("Copy path")));
            }
            _ => {}
        }
        items.push(if self.selected(state).contains(&surface) {
            Item::new("selected", t("Close selected tabs"))
        } else {
            Item::new("close", t("Close"))
        });
        items.extend([
            Item::new("others", t("Close others")).disabled(count <= 1),
            Item::new("right", t("Close to the right")).disabled(index + 1 >= count),
            Item::new("all", t("Close all")),
        ]);
        self.menu = Some((MenuState::new(items, position), surface));
        window.focus(&self.menu_focus, cx);
        cx.notify();
    }

    fn pick_tab_menu(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, surface)) = self.menu.take() else {
            return;
        };
        cx.notify();
        let Some(state) = self.state(cx) else {
            return;
        };
        let tabs = state.surfaces.clone();
        match id {
            "main" => self.move_to_main_view(&surface, cx),
            "rename" => self.rename_device(window, cx),
            "keep" => self.keep_file(&surface, cx),
            "copy" => {
                if let Some(path) = surface.file_path() {
                    self.files.update(cx, |files, cx| files.copy_path(path, cx));
                }
            }
            "selected" => self.close_surfaces(self.selected(state), cx),
            "others" => {
                self.close_surfaces(tabs.into_iter().filter(|s| *s != surface).collect(), cx);
            }
            "right" => {
                let after = tabs.into_iter().skip_while(|s| *s != surface).skip(1);
                self.close_surfaces(after.collect(), cx);
            }
            "all" => self.close_surfaces(tabs, cx),
            _ => self.close_surface(surface, cx),
        }
    }

    fn on_menu_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some((menu, _)) = self.menu.as_mut() else {
            return;
        };
        match menu.key(&event.keystroke.key) {
            KeyOutcome::Pick(id) => self.pick_tab_menu(&id, window, cx),
            KeyOutcome::Dismiss => self.menu = None,
            KeyOutcome::Moved => {}
            KeyOutcome::Ignored => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The open tab menu, above everything.
    pub(super) fn tab_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (menu, _) = self.menu.as_ref()?;
        let (pick, hover, dismiss) = (cx.entity(), cx.entity(), cx.entity());
        let menu = context_menu::render(
            menu,
            theme,
            move |id, window, cx| pick.update(cx, |this, cx| this.pick_tab_menu(id, window, cx)),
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
        );
        Some(
            div()
                .track_focus(&self.menu_focus)
                .on_key_down(cx.listener(Self::on_menu_key))
                .child(menu)
                .into_any_element(),
        )
    }

    /// The tabs and the add button, scrolling under arrows once they no longer fit.
    pub(super) fn tab_strip(
        &mut self,
        state: &PanelState,
        add_trigger: impl IntoElement,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let overflow = self.strip.overflow.get();
        if self.strip.shown != state.active
            && let Some(index) = state
                .surfaces
                .iter()
                .position(|surface| state.active.as_ref() == Some(surface))
        {
            self.strip.scroll.scroll_to_item(index);
            self.strip.shown = state.active.clone();
        }
        let selected = self.selected(state);
        let tabs: Vec<AnyElement> = state
            .surfaces
            .iter()
            .map(|surface| {
                let active = state.active.as_ref() == Some(surface);
                self.tab(
                    surface.clone(),
                    active,
                    selected.contains(surface),
                    theme,
                    cx,
                )
            })
            .collect();
        let (scroll, held) = (self.strip.scroll.clone(), self.strip.overflow.clone());
        let this = cx.weak_entity();
        let arrows = f32::from(u8::from(overflow.any)) * 54.;
        let measure = canvas(
            move |_, _, cx| {
                // The arrows take their room from the tabs, so it counts as free without them.
                let max = f32::from(scroll.max_offset().x);
                let at = -f32::from(scroll.offset().x);
                let any = max - arrows > EDGE;
                let next = Overflow {
                    left: any && at > EDGE,
                    right: any && at < max - EDGE,
                    any,
                };
                if held.replace(next) != next {
                    let this = this.clone();
                    cx.defer(move |cx| {
                        let _ = this.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_0();
        let arrow = |id: &'static str, glyph, label: &'static str, enabled: bool, way: f32| {
            ghost_button(id, Some(glyph), None, 24., theme)
                .tip(label)
                .when(!enabled, |button| button.opacity(0.64))
                .when(enabled, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        let scroll = &this.strip.scroll;
                        let step = f32::from(scroll.bounds().size.width * 0.75).max(120.);
                        let max = f32::from(scroll.max_offset().x);
                        let at = (-f32::from(scroll.offset().x) + way * step).clamp(0., max);
                        scroll.set_offset(point(px(-at), px(0.)));
                        cx.notify();
                    }))
                })
        };
        let arrows = overflow.any.then(|| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(dp(2.))
                .child(arrow(
                    "tabs-left",
                    "chevron-left",
                    t("Scroll tabs left"),
                    overflow.left,
                    -1.,
                ))
                .child(arrow(
                    "tabs-right",
                    "chevron-right",
                    t("Scroll tabs right"),
                    overflow.right,
                    1.,
                ))
        });
        div()
            .relative()
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .gap_1()
            .child(
                div()
                    .id("right-panel-tabs")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .gap_1()
                    .overflow_x_scroll()
                    .track_scroll(&self.strip.scroll)
                    .children(tabs)
                    .child(add_trigger),
            )
            .child(measure)
            .children(arrows)
            .into_any_element()
    }

    /// The tab of one surface (`RightPanelTab`): `h-6 rounded-md pl-1.5 pr-2 text-xs`, its icon
    /// turning into the close button while the tab is hovered.
    fn tab(
        &self,
        surface: Surface,
        active: bool,
        selected: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut tint = None;
        let mut dot = None;
        let (glyph, title): (&str, SharedString) = match &surface {
            Surface::Diff => ("file-diff", t("Diff").into()),
            Surface::Files => ("files", t("Files").into()),
            Surface::LinkedItems => ("link-2", t("Linked items").into()),
            Surface::Subagents => {
                dot = self.subagents_dot(theme, cx);
                ("bot", t("Subagents").into())
            }
            Surface::File(_) => {
                let path = surface.file_path().unwrap_or_default();
                let (glyph, light, dark) = crate::file_icons::file_icon(path);
                tint = Some(gpui_kit::rgb(if theme.is_dark() { dark } else { light }).into());
                (glyph, crate::files::model::name_of(path).to_owned().into())
            }
            Surface::Attachment(id) => {
                let name = self
                    .attachment(id, cx)
                    .map(|preview| preview.read(cx).item.name.clone())
                    .unwrap_or_default();
                let (glyph, light, dark) = crate::file_icons::file_icon(&name);
                tint = Some(gpui_kit::rgb(if theme.is_dark() { dark } else { light }).into());
                (glyph, name.into())
            }
            Surface::Thread(_) => {
                let threads = &self.session.read(cx).shell.threads;
                let chat = surface.thread_id().and_then(|id| threads.get(&id));
                // `sideChatTabState`; what waits on the user is `--info`.
                dot = chat.and_then(|chat| {
                    if logic::asks(chat) {
                        Some(gpui_kit::rgb(INFO).into())
                    } else {
                        logic::shell_active(chat).then_some(theme.muted_foreground)
                    }
                });
                match chat {
                    Some(chat) if !chat.is_side_chat() => {
                        ("bot", logic::display_title(&chat.title).into())
                    }
                    Some(chat) => ("messages-square", chat.title.clone().into()),
                    None => ("messages-square", t("Thread").into()),
                }
            }
            Surface::Device => (
                self.device.read(cx).platform_icon(cx),
                self.state(cx)
                    .and_then(|state| state.device_title.clone())
                    .map(SharedString::from)
                    .or_else(|| self.device.read(cx).tab_title(cx))
                    .unwrap_or_else(|| t("Device").into()),
            ),
            Surface::Terminal(id) => (
                "square-terminal",
                self.terminal.read(cx).panel_title(id, cx),
            ),
            Surface::Issue(id) => {
                let state = self
                    .thread_key(cx)
                    .and_then(|key| self.issues.get(&(key, id.clone())))
                    .and_then(|panel| panel.read(cx).state_glyph(theme));
                let glyph = state.map_or("circle-dot", |(glyph, ink)| {
                    tint = Some(ink);
                    glyph
                });
                let issue = surface.issue_ref().unwrap_or_default();
                let key = issue["key"].as_str().unwrap_or_default();
                // A git host numbers its issues; other trackers name them.
                let numbered = key.bytes().all(|byte| byte.is_ascii_digit());
                let title = if numbered {
                    format!("#{key}")
                } else {
                    key.to_owned()
                };
                (glyph, title.into())
            }
            // `PullRequestSurfaceIcon`: the state's glyph once read, else a muted one.
            Surface::PullRequest(id) => {
                let shown = self
                    .thread_key(cx)
                    .and_then(|key| self.pull_requests.get(&(key, id.clone())))
                    .filter(|panel| panel.read(cx).is_read());
                let glyph = match shown {
                    Some(panel) => {
                        let (glyph, ink) = panel.read(cx).state_glyph(theme);
                        tint = Some(ink);
                        glyph
                    }
                    None => "git-pull-request-arrow",
                };
                let number = surface
                    .pull_request_ref()
                    .map(|reference| reference.number)
                    .unwrap_or_default();
                (glyph, format!("#{number}").into())
            }
        };
        let preview = self.state(cx).and_then(|state| state.preview.as_ref()) == Some(&surface);
        let group: SharedString = format!("right-panel-tab-{surface:?}").into();
        let renamed = surface == Surface::Device && self.renaming.is_some();
        let hover = theme.accent.opacity(0.6);
        let foreground = theme.foreground;
        let close_label: SharedString = tr!("Close {title}", title).into();
        div()
            .id(SharedString::from(format!("tab-{surface:?}")))
            .group(group.clone())
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(2.))
            .h(dp(24.))
            .max_w(dp(144.))
            .pl(dp(6.))
            .pr(dp(8.))
            .rounded(dp(6.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .map(|tab| {
                if selected {
                    let (fill, hover) = (theme.primary.opacity(0.15), theme.primary.opacity(0.2));
                    tab.bg(fill)
                        .text_color(theme.foreground)
                        .hover(move |style| style.bg(hover))
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                                .rounded(dp(6.))
                                .border_1()
                                .border_color(theme.primary.opacity(0.5)),
                        )
                } else if active {
                    tab.bg(theme.accent).text_color(theme.foreground)
                } else {
                    tab.text_color(theme.muted_foreground)
                        .hover(move |style| style.bg(hover).text_color(foreground))
                }
            })
            .on_click(cx.listener({
                let surface = surface.clone();
                move |this, event: &gpui_kit::ClickEvent, window, cx| {
                    let active = this.state(cx).and_then(|state| state.active.clone());
                    if let Some(active) = active.filter(|_| event.modifiers().shift) {
                        this.selection = (active != surface).then(|| (active, surface.clone()));
                        cx.notify();
                        return;
                    }
                    this.activate(surface.clone(), window, cx);
                    if event.click_count() == 2 {
                        this.keep_file(&surface, cx);
                        if surface == Surface::Device {
                            this.rename_device(window, cx);
                        }
                    }
                }
            }))
            .on_aux_click(cx.listener({
                let surface = surface.clone();
                move |this, event: &gpui_kit::ClickEvent, _, cx| {
                    if event.is_middle_click() {
                        cx.stop_propagation();
                        this.close_surface(surface.clone(), cx);
                    }
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let surface = surface.clone();
                    move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.open_tab_menu(surface.clone(), event.position, window, cx);
                    }
                }),
            )
            .when(!renamed, |tab| {
                let this = cx.weak_entity();
                tab.on_drag(DragTab(surface.clone()), move |dragged, _, _, cx| {
                    let _ = this.update(cx, |this, cx| {
                        let state = this.state(cx).cloned().unwrap_or_default();
                        if !this.selected(&state).contains(&dragged.0) {
                            this.selection = None;
                            cx.notify();
                        }
                    });
                    cx.new(|_| gpui_kit::Empty)
                })
                .on_drag_move(cx.listener({
                    let surface = surface.clone();
                    move |this, event: &DragMoveEvent<DragTab>, _, cx| {
                        let dragged = event.drag(cx).0.clone();
                        let (tab, pointer) = (event.bounds, event.event.position);
                        if tab.left() <= pointer.x && pointer.x <= tab.right() {
                            let right = pointer.x > tab.center().x;
                            this.drag_tab(&dragged, &surface, right, cx);
                        }
                    }
                }))
            })
            .child(
                div()
                    .id(SharedString::from(format!("close-{surface:?}")))
                    .relative()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(dp(16.))
                    .rounded(dp(4.))
                    .hover(|style| style.bg(theme.muted))
                    .child(
                        div()
                            .relative()
                            .group_hover(group.clone(), Styled::invisible)
                            .child(
                                icon(glyph, dp(12.), gpui_kit::transparent_black()).text_color(
                                    tint.unwrap_or(if active {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    }),
                                ),
                            )
                            .children(dot.map(|ink| {
                                div()
                                    .absolute()
                                    .top(dp(-2.))
                                    .right(dp(-2.))
                                    .size(dp(6.))
                                    .rounded_full()
                                    .bg(ink)
                            })),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(dp(2.))
                            .left(dp(2.))
                            .invisible()
                            .group_hover(group, Styled::visible)
                            .child(icon("x", dp(12.), theme.foreground)),
                    )
                    // GPUI keeps a tooltip up while the pointer is inside its trigger, even
                    // under a dialog opened from the keyboard; the web's closes with the dialog.
                    .when(!self.modal_open, |close| close.tip(close_label))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_surface(surface.clone(), cx);
                    })),
            )
            .child(match self.renaming.as_ref().filter(|_| renamed) {
                Some(input) => self.rename_field(input, theme, cx),
                None => div()
                    .min_w_0()
                    .truncate()
                    .when(preview, Styled::italic)
                    .child(title)
                    .into_any_element(),
            })
            .into_any_element()
    }
}
