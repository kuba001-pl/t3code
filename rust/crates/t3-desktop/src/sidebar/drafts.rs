//! Unsent new threads above the thread rows (`SidebarDraftBlock.tsx`).

use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Point, SharedString, StatefulInteractiveElement, Styled, Window, div,
    px,
};

use super::{Pick, Sidebar, draft_mark, icon_size};
use crate::composer::{DraftRow, SavedDrafts};
use crate::context_menu::{Item, MenuState};
use crate::i18n::t;
use crate::prefs::dp;
use crate::project_icon::project_icon;
use crate::session::{OpenProjectSettings, Page, Session};
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

impl Sidebar {
    /// The rows and the line under them, or nothing without drafts.
    pub(super) fn draft_block(
        &self,
        session: &Session,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let open = (session.page == Page::Chat)
            .then(|| session.open_draft_home())
            .flatten()
            .map(|(id, _)| id);
        let mut block: Vec<AnyElement> = SavedDrafts::rows(cx)
            .into_iter()
            .filter(|row| !session.shell.threads.contains_key(&row.id))
            .filter(|row| {
                let projects = self.arrangement.projects.as_ref();
                projects.is_none_or(|projects| projects.contains(&row.home.project))
            })
            .filter_map(|row| {
                let active = open.as_ref() == Some(&row.id);
                self.draft_row(row, active, session, theme, cx)
            })
            .collect();
        if !block.is_empty() {
            block.push(
                div()
                    .flex_none()
                    .mx(dp(10.))
                    .my(dp(6.))
                    .h(px(1.))
                    .bg(theme.sidebar_border.opacity(0.6))
                    .into_any_element(),
            );
        }
        block
    }

    /// `SidebarDraftRow`; a draft of a project that is gone has no row.
    fn draft_row(
        &self,
        row: DraftRow,
        active: bool,
        session: &Session,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let project = (session.shell.projects.iter()).find(|p| p.id == row.home.project)?;
        let hint = self.list_row(super::Listed::Draft(row.id.clone(), row.home.clone()), cx);
        let name = self.project_name(project);
        let group = SharedString::from(format!("draft-row-{}", row.id));
        let ink = theme.foreground;
        let discard = {
            let id = row.id.clone();
            div()
                .id("discard-draft")
                .flex()
                .items_center()
                .h(dp(20.))
                .px_1()
                .rounded(dp(6.))
                .cursor_pointer()
                .opacity(0.)
                .group_hover(group.clone(), |style| style.opacity(1.))
                .text_color(theme.muted_foreground)
                .hover(move |style| style.text_color(ink))
                .tip(t("Discard draft"))
                .child(icon("x", dp(12.), theme.muted_foreground))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.session
                        .update(cx, |session, cx| session.discard_draft(id.clone(), cx));
                }))
        };
        let surface = self
            .surface(active, true, false, None, theme)
            .flex()
            .flex_col()
            .h(super::row_layout::card_height(78.))
            .px(dp(10.))
            .py(dp(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .h(dp(20.))
                    .child(draft_mark(theme))
                    .child(project_icon(Some(project), name, icon_size(), theme))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.secondary_label)
                            .child(name.to_owned()),
                    )
                    .child(super::hinted(div().child(discard), hint, theme)),
            )
            .child(
                div()
                    .mt(dp(2.))
                    .truncate()
                    .text_sm()
                    .line_height(dp(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground.opacity(0.9))
                    .child(row.preview.clone()),
            );
        let menu_row = row.clone();
        Some(
            div()
                .id(group.clone())
                .group(group)
                .flex_none()
                .py(super::row_layout::pad())
                .mb(px(1.))
                .child(surface)
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        // Keeps an ancestor from taking the focus the menu asks for.
                        window.prevent_default();
                        this.open_draft_menu(&menu_row, event.position, window, cx);
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.session.update(cx, |session, cx| {
                        session.open_draft(row.id.clone(), row.home.clone(), cx);
                    });
                }))
                .into_any_element(),
        )
    }

    /// `buildDraftActionMenuItems`.
    fn open_draft_menu(
        &mut self,
        row: &DraftRow,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = self.session.read(cx).project_root(&row.home.project);
        let mut entries: Vec<(SharedString, Pick)> = Vec::new();
        let copy = Item::new("copy", t("Copy")).icon("copy");
        let copy = match path {
            Some(path) => {
                entries.push((
                    "copy-path".into(),
                    Box::new(move |_, _, cx| {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(path));
                    }),
                ));
                copy.submenu(vec![Item::new("copy-path", t("Path")).icon("folder")])
            }
            None => copy.disabled(true),
        };
        let project = row.home.project.clone();
        entries.push((
            "project-settings".into(),
            Box::new(move |this, _, cx| {
                this.session
                    .update(cx, |_, cx| cx.emit(OpenProjectSettings(project)));
            }),
        ));
        let id = row.id.clone();
        entries.push((
            "discard".into(),
            Box::new(move |this, _, cx| {
                this.session
                    .update(cx, |session, cx| session.discard_draft(id, cx));
            }),
        ));
        let items = vec![
            copy,
            Item::new("project-settings", t("Project settings")).icon("settings"),
            Item::new("discard", t("Discard draft"))
                .icon("trash-2")
                .destructive()
                .separated(),
        ];
        self.show_menu(None, MenuState::new(items, position), entries, window, cx);
    }
}
