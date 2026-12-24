//! What the card shows and in which order (`threadDetailsItems.ts`, `ThreadDetailsItemsMenu.tsx`,
//! `ThreadDetailsBlocks.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, InteractiveElement, IntoElement, ParentElement,
    Pixels, Point, Render, SharedString, StatefulInteractiveElement, Styled, Window, deferred, div,
    px,
};
use serde_json::{Map, Value, json};

use super::ThreadDetails;
use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::settings::store;
use crate::theme::{Theme, radius};
use crate::ui::{icon, theme};

/// `THREAD_DETAILS_ITEMS` this client has: the id settings keep, and its label.
pub const ITEMS: [(&str, &str); 15] = [
    ("environment", "Environment and worktree"),
    ("openIn", "Open in editor"),
    ("scripts", "Project scripts"),
    ("branch", "Branch and pull request"),
    ("gitActions", "Git actions"),
    ("repositories", "Repositories"),
    ("changes", "Changes"),
    ("servers", "Servers"),
    ("automations", "Automations"),
    ("lineage", "Lineage"),
    ("sideChats", "Side chats"),
    ("tasks", "Agent tasks"),
    ("usage", "Usage limits"),
    ("context", "Context window"),
    ("machineLoad", "Machine load"),
];

/// `defaultVisible: false`.
const HIDDEN: [&str; 4] = ["tasks", "usage", "context", "machineLoad"];

/// `THREAD_DETAILS_BLOCKS`: what moves as one. Neighbours of a group share a section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    Environment,
    OpenIn,
    Scripts,
    Branch,
    Git,
    Repositories,
    Servers,
    Automations,
    Relationships,
    Tasks,
    Usage,
    Context,
    MachineLoad,
}

const BLOCKS: [Block; 13] = [
    Block::Environment,
    Block::OpenIn,
    Block::Scripts,
    Block::Branch,
    Block::Git,
    Block::Repositories,
    Block::Servers,
    Block::Automations,
    Block::Relationships,
    Block::Tasks,
    Block::Usage,
    Block::Context,
    Block::MachineLoad,
];

impl Block {
    fn id(self) -> &'static str {
        match self {
            Self::Environment => "environment",
            Self::OpenIn => "openIn",
            Self::Scripts => "scripts",
            Self::Branch => "branch",
            Self::Git => "git",
            Self::Repositories => "repositories",
            Self::Servers => "servers",
            Self::Automations => "automations",
            Self::Relationships => "relationships",
            Self::Tasks => "tasks",
            Self::Usage => "usage",
            Self::Context => "context",
            Self::MachineLoad => "machineLoad",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Environment => t("Environment and worktree"),
            Self::OpenIn => t("Open in editor"),
            Self::Scripts => t("Project scripts"),
            Self::Branch => t("Branch and pull request"),
            Self::Git => t("Git actions"),
            Self::Repositories => t("Repositories"),
            Self::Servers => crate::i18n::meaning(0x89b4_7ad6_c148_43e3, "Servers"),
            Self::Automations => t("Automations"),
            Self::Relationships => t("Lineage and side chats"),
            Self::Tasks => t("Agent tasks"),
            Self::Usage => t("Usage limits"),
            Self::Context => t("Context window"),
            Self::MachineLoad => t("Machine load"),
        }
    }

    pub fn group(self) -> Option<&'static str> {
        match self {
            Self::Environment | Self::OpenIn | Self::Scripts => Some("workspace"),
            Self::Branch | Self::Git | Self::Repositories => Some("versionControl"),
            _ => None,
        }
    }

    /// The height of the row its grip sits beside.
    fn grip_height(self) -> f32 {
        match self {
            Self::Usage | Self::Context | Self::MachineLoad => 24.,
            _ => 32.,
        }
    }
}

/// The settings' choices that differ from the defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct Visibility {
    chosen: Map<String, Value>,
    /// `threadDetailsUsageEnabled`, the retired Labs toggle: usage and context show until chosen.
    usage: bool,
}

impl Visibility {
    pub fn has(&self, id: &str) -> bool {
        self.chosen(id).unwrap_or_else(|| self.default(id))
    }

    fn chosen(&self, id: &str) -> Option<bool> {
        self.chosen.get(id).and_then(Value::as_bool)
    }

    fn default(&self, id: &str) -> bool {
        match id {
            "usage" | "context" => self.usage,
            "repositories" => self.chosen("gitActions").unwrap_or(true),
            _ => !HIDDEN.contains(&id),
        }
    }
}

pub fn visibility(cx: &mut App) -> Visibility {
    let chosen = store::client_value("threadDetailsItems", cx);
    Visibility {
        chosen: chosen.as_object().cloned().unwrap_or_default(),
        usage: store::client_value("threadDetailsUsageEnabled", cx) == true,
    }
}

pub fn visible_count(cx: &mut App) -> usize {
    let visible = visibility(cx);
    ITEMS.iter().filter(|(id, _)| visible.has(id)).count()
}

/// `resolveThreadDetailsOrder`: the saved order, with a block it never mentions after its default
/// neighbour.
pub fn order(cx: &mut App) -> Vec<Block> {
    let saved = store::client_value("threadDetailsOrder", cx);
    let mut order: Vec<Block> = Vec::new();
    for id in saved.as_array().into_iter().flatten() {
        if let Some(block) = BLOCKS.into_iter().find(|block| *id == block.id())
            && !order.contains(&block)
        {
            order.push(block);
        }
    }
    for (index, block) in BLOCKS.into_iter().enumerate() {
        if !order.contains(&block) {
            let after = index
                .checked_sub(1)
                .and_then(|before| order.iter().position(|b| *b == BLOCKS[before]));
            order.insert(after.map_or(0, |at| at + 1), block);
        }
    }
    order
}

/// `moveThreadDetailsBlock`; the default order saves as `[]`.
fn move_block(block: Block, target: Block, cx: &mut App) {
    let mut next = order(cx);
    let (Some(from), Some(to)) = (
        next.iter().position(|b| *b == block),
        next.iter().position(|b| *b == target),
    ) else {
        return;
    };
    let moved = next.remove(from);
    next.insert(to, moved);
    let ids: Vec<&str> = if next == BLOCKS {
        Vec::new()
    } else {
        next.iter().map(|block| block.id()).collect()
    };
    store::set_client(vec![("threadDetailsOrder".into(), json!(ids))], cx);
}

/// `setThreadDetailsItem`.
fn set_item(id: &str, shown: bool, cx: &mut App) {
    let visible = visibility(cx);
    let mut chosen = visible.chosen.clone();
    // Repositories follow the git actions only until either is chosen.
    if id == "gitActions" && !chosen.contains_key("repositories") {
        chosen.insert("repositories".into(), json!(visible.has("repositories")));
    }
    if shown == visible.default(id) {
        chosen.remove(id);
    } else {
        chosen.insert(id.to_owned(), Value::Bool(shown));
    }
    store::set_client(
        vec![("threadDetailsItems".into(), Value::Object(chosen))],
        cx,
    );
}

/// Anything differs from the defaults.
pub fn customized(cx: &mut App) -> bool {
    let visible = visibility(cx);
    ITEMS
        .iter()
        .any(|(id, _)| visible.has(id) == HIDDEN.contains(id))
        || order(cx) != BLOCKS
}

/// `RESET_THREAD_DETAILS_ITEMS`.
pub fn reset(cx: &mut App) {
    store::set_client(
        vec![
            ("threadDetailsItems".into(), json!({})),
            ("threadDetailsOrder".into(), json!([])),
        ],
        cx,
    );
}

/// The menu's rows, which the card's context menu and Settings share. `changed` runs after each
/// choice.
pub fn menu_rows<T: 'static>(
    theme: &Theme,
    cx: &mut Context<T>,
    changed: impl Fn(&mut T, bool, &mut Context<T>) + Clone + 'static,
) -> Div {
    let visible = visibility(cx);
    let customized = customized(cx);
    let checks = ITEMS.map(|(id, label)| {
        let shown = visible.has(id);
        let changed = changed.clone();
        menu::checkbox(id, shown, t(label), theme).on_click(cx.listener(move |this, _, _, cx| {
            set_item(id, !shown, cx);
            changed(this, false, cx);
        }))
    });
    div()
        .child(menu::group_label(t("Show in thread details"), theme))
        .children(checks)
        .child(menu::separator(theme))
        .child(
            menu::row("details-items-reset", theme)
                .child(menu::Name(
                    crate::i18n::meaning(0xe373_8ef0_423d_dfe7, "Reset to default").into(),
                ))
                .when(!customized, |row| row.opacity(0.64).cursor_default())
                .when(customized, |row| {
                    row.on_click(cx.listener(move |this, _, _, cx| {
                        reset(cx);
                        changed(this, true, cx);
                    }))
                }),
        )
}

/// The block under the pointer while its grip is dragged (`DragOverlay`).
struct Dragged(Block);

impl Render for Dragged {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        crate::assets::base_text(div())
            .font_family(crate::prefs::ui_font())
            .flex()
            .items_center()
            .h(dp(32.))
            .gap(dp(10.))
            .px(dp(10.))
            .rounded(radius())
            .border_1()
            .border_color(theme.border.opacity(0.65))
            .bg(theme.popover)
            .shadow_md()
            .map(crate::ui::css_blur)
            .text_size(dp(13.))
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(theme.foreground.opacity(0.8))
            .child(icon("grip-vertical", dp(12.), theme.muted_foreground))
            .child(self.0.label())
    }
}

impl ThreadDetails {
    /// `BlockGrip`: a block with the grip in its left gutter, which drags it to another's place.
    pub(super) fn movable(
        &self,
        block: Block,
        rows: AnyElement,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group: SharedString = format!("details-block-{}", block.id()).into();
        let target = group.clone();
        let ink = theme.muted_foreground.opacity(0.7);
        let line = theme.primary;
        let order = order(cx);
        let at = order.iter().position(|b| *b == block);
        let below = self
            .dragging
            .and_then(|dragged| order.iter().position(|b| *b == dragged))
            < at;
        let dimmed = self.dragging == Some(block) && cx.has_active_drag();
        let this = cx.weak_entity();
        div()
            .id(block.id())
            .group(group.clone())
            .relative()
            .when(dimmed, |row| row.opacity(0.4))
            .child(
                div()
                    .id("grip")
                    .absolute()
                    .left(dp(-8.))
                    .top_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(dp(10.))
                    .h(px(block.grip_height()))
                    .cursor_grab()
                    .opacity(0.)
                    .group_hover(group, |style| style.opacity(1.))
                    .child(icon("grip-vertical", dp(12.), ink))
                    .on_drag(DragBlock(block), move |dragged, _, _, cx| {
                        let block = dragged.0;
                        let _ = this.update(cx, |this, cx| {
                            this.dragging = Some(block);
                            cx.notify();
                        });
                        cx.new(|_| Dragged(block))
                    }),
            )
            .child(rows)
            // The line marks where the block lands: after its target when it moves down.
            .child(
                div()
                    .absolute()
                    .left_2()
                    .right_2()
                    .h(dp(2.))
                    .rounded_full()
                    .map(|rule| {
                        if below {
                            rule.bottom(px(-1.))
                        } else {
                            rule.top(px(-1.))
                        }
                    })
                    .when(self.dragging != Some(block), |rule| {
                        // The cursor gives it the hitbox a group's drag style needs.
                        rule.cursor_default()
                            .group_drag_over::<DragBlock>(target, move |style| style.bg(line))
                    }),
            )
            .on_drop(cx.listener(move |this, dragged: &DragBlock, _, cx| {
                this.dragging = None;
                if dragged.0 != block {
                    move_block(dragged.0, block, cx);
                }
                cx.notify();
            }))
            .into_any_element()
    }

    /// The card's context menu.
    pub(super) fn items_menu(
        &self,
        at: Point<Pixels>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = menu_rows(theme, cx, |this: &mut Self, reset, cx| {
            if reset {
                this.close_menu(cx);
            }
            cx.notify();
        });
        self.pointer_menu(at, rows, theme, cx)
    }

    /// The workspace folder's own menu, where the run context row was right-clicked.
    pub(super) fn path_menu(
        &self,
        at: Point<Pixels>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let row = menu::row("details-copy-path", theme)
            .child(menu::glyph("copy", theme.muted_foreground))
            .child(menu::Name(t("Copy full path").into()))
            .on_click(cx.listener(|this, _, _, cx| {
                this.close_menu(cx);
                if let Some(path) = this.session.read(cx).workspace_folder() {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(path));
                }
            }));
        self.pointer_menu(at, row, theme, cx)
    }

    /// A menu under the pointer, or on its other side when it does not fit.
    fn pointer_menu(
        &self,
        at: Point<Pixels>,
        rows: impl IntoElement,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        deferred(
            gpui_kit::anchored()
                .position(at)
                .offset(gpui_kit::point(px(0.), dp(4.)))
                .child(
                    menu::surface(theme)
                        .id("details-pointer-menu")
                        .min_w(dp(128.))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_menu(cx)))
                        .child(rows),
                ),
        )
        .with_priority(3)
        .into_any_element()
    }
}

/// A block in flight.
struct DragBlock(Block);
