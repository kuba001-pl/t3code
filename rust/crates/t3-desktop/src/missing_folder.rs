//! `MissingWorkspaceWarning`: the open thread's folder is gone, and what can be done about it.

use gpui_kit::{
    AnyElement, App, Entity, InteractiveElement as _, IntoElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div,
};

use crate::alert::{Alert, Tone};
use crate::i18n::t;
use crate::pr_detail::render::{Kind, xs_button};
use crate::prefs::dp;
use crate::session::{Folder, RequestThreadMove, Session, Whereto};
use crate::theme::Theme;
use crate::thread_view::content_lane;

pub fn draw(session: &Entity<Session>, theme: &Theme, cx: &App) -> Option<AnyElement> {
    let missing = session.read(cx).missing_folder()?;
    let button = |id: &'static str, label: &'static str, kind| {
        xs_button(id, None, Some(label.into()), kind, theme).tab_index(0)
    };
    let moves = missing.can_move.then(|| {
        let ask = |to: Whereto| {
            let (session, thread) = (session.clone(), missing.thread.clone());
            move |_: &gpui_kit::ClickEvent, _: &mut gpui_kit::Window, cx: &mut App| {
                let (to, thread) = (to.clone(), thread.clone());
                session.update(cx, |_, cx| cx.emit(RequestThreadMove { thread, to }));
            }
        };
        let (label, folder) = if missing.of_project {
            (t("Change project folder"), Folder::Project)
        } else {
            (t("Choose folder"), Folder::Thread)
        };
        [
            button("missing-folder-choose", label, Kind::Primary)
                .on_click(ask(Whereto::Folder(folder))),
            button(
                "missing-folder-scratch",
                t("Continue without project"),
                Kind::Outline,
            )
            .on_click(ask(Whereto::Scratch)),
        ]
    });
    let again = if missing.checking {
        button("missing-folder-check", t("Checking…"), Kind::Ghost).opacity(0.64)
    } else {
        let session = session.clone();
        button("missing-folder-check", t("Check again"), Kind::Ghost)
            .on_click(move |_, _, cx| session.update(cx, Session::check_folder))
    };
    let actions = div().flex().flex_wrap().gap(dp(6.));
    let actions = actions.children(moves.into_iter().flatten()).child(again);
    let body = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .font_family(crate::prefs::mono_font())
                .child(missing.path),
        )
        .child(actions);
    let card = Alert {
        tone: Tone::Warning,
        glyph: "folder-x",
        glyph_ink: None,
        title: Some(t("Workspace folder missing").into()),
        body: body.into_any_element(),
        action: None,
        compact: true,
        glass: false,
    };
    Some(content_lane(div().py_3().child(card.draw(theme))).into_any_element())
}
