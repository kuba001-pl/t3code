//! The question before a push to the default branch (`GitActionsControl.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Window, div,
};

use super::ThreadDetails;
use super::git::{Pending, Run};
use super::git_logic;
use crate::dialog::{self, Dismissed};
use crate::i18n::t;
use crate::ui::theme;

pub struct DefaultBranchDialog {
    details: Entity<ThreadDetails>,
    pending: Pending,
    /// Abort, continue here, and continue on a feature branch.
    stops: [FocusHandle; 3],
}

impl EventEmitter<Dismissed> for DefaultBranchDialog {}

impl DefaultBranchDialog {
    pub fn new(
        details: Entity<ThreadDetails>,
        pending: Pending,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let stops = [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()];
        window.focus(&stops[0], cx);
        Self {
            details,
            pending,
            stops,
        }
    }

    fn proceed(&mut self, feature_branch: bool, cx: &mut Context<Self>) {
        let run = Run {
            feature_branch,
            expected_branch: Some(self.pending.branch.clone()),
            ..Run::new(self.pending.action, self.pending.folder.clone())
        };
        self.details
            .update(cx, |details, cx| details.start(run, cx));
        cx.emit(Dismissed);
    }
}

impl Render for DefaultBranchDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let Pending {
            folder,
            action,
            branch,
            commits,
            terms,
        } = &self.pending;
        let copy = git_logic::default_branch_copy(*action, branch, *commits, *terms);
        let status = self.details.read(cx).git_status(folder, cx);
        let changes = status.is_none_or(|status| status.changes);
        let blocked = git_logic::no_feature_branch(*action, branch, changes);
        let [abort, here, feature] = &self.stops;
        let footer = dialog::bare_footer()
            .flex_wrap()
            .child(
                dialog::outline_button(true, "default-branch-abort", t("Abort"), abort, &theme)
                    .mr_auto()
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Dismissed))),
            )
            .child(
                dialog::outline_button(true, "default-branch-here", copy.proceed, here, &theme)
                    .on_click(cx.listener(|this, _, _, cx| this.proceed(false, cx))),
            )
            .child(
                dialog::submit_button(
                    true,
                    t("Check out feature branch & continue"),
                    blocked.is_some(),
                    feature,
                    &theme,
                )
                .when(blocked.is_none(), |button| {
                    button.on_click(cx.listener(|this, _, _, cx| this.proceed(true, cx)))
                }),
            );
        let close = cx.entity().downgrade();
        dialog::Frame {
            id: "default-branch-dialog",
            width: 576.,
            title: copy.title.into(),
            description: Some(copy.description.into()),
            header: blocked.map(|reason| {
                div()
                    .text_xs()
                    .line_height(gpui_kit::px(16.))
                    .text_color(theme.muted_foreground)
                    .child(reason)
                    .into_any_element()
            }),
            no_panel: true,
            stops: self.stops.to_vec(),
            ..Default::default()
        }
        .render(div(), footer, &theme, move |_, cx| {
            let _ = close.update(cx, |_, cx| cx.emit(Dismissed));
        })
    }
}
