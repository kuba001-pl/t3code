//! `WorktreesSettingsPanel`: creation, branches (`BranchNamingSettings`), cleanup.

use gpui_kit::{AnyElement, Context, IntoElement, ParentElement, Styled, Window, div};
use serde_json::Value;

use super::choices;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{SettingsView, page_section, title};
use crate::theme::Theme;

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let mut creation = Vec::new();
    // `WorktreesDirectoryRow` only where every environment supports a custom location.
    if view.capability("worktreesDirectory", cx) {
        let directory = view.str("worktreesDirectory", cx);
        let field = view.text_field(
            "worktrees-directory",
            &directory,
            crate::i18n::meaning(0x32cf_7644_d9c2_ba41, "Default"),
            Some(288.),
            window,
            cx,
            |this, text, cx| this.update(vec![("worktreesDirectory", Value::from(text))], cx),
        );
        creation.push(
            Row::new(title("storage-worktrees-location"))
                .description(
                    t("Folder where new worktrees are created, on any drive, such as D:\\worktrees or ~/worktrees. Existing worktrees stay where they are. Leave empty to use the T3 home folder."),
                )
                .reset(view.reset_for("worktrees-directory", "worktreesDirectory", theme, cx))
                .control(field)
                .render(theme),
        );
    }
    creation.push(view.switch_row(
        "start-from-origin",
        t("Uses the latest commit of the base branch’s tracked remote branch, even if its name differs. Otherwise uses the same-named branch on origin. Uses your local branch if that remote branch is missing."),
        "newWorktreesStartFromOrigin",
        theme,
        cx,
    ));
    let submodules = view.select_row(
        "worktree-submodules",
        t("How new worktrees populate git submodules. Projects and their t3.json can override it."),
        "worktreeSubmodules",
        choices(&[
            ("recursive", t("Recursive")),
            ("top-level", t("Top level only")),
            ("none", t("Skip")),
        ]),
        160.,
        theme,
        cx,
    );
    creation.push(view.advanced("worktree-creation", vec![submodules], theme, cx));

    let mode = view.str("branchNamingMode", cx);
    let mut branches = vec![Row::new(title("worktree-branch-naming"))
        .description(if mode == "semantic" {
            t("The model chooses a prefix that describes the work, such as feat/add-search, fix/login-timeout, or refactor/auth.")
        } else {
            t("Choose how new worktree branches are named from your first message.")
        })
        .reset(view.reset_for("worktree-branch-naming", "branchNamingMode", theme, cx))
        .control(view.select(
            "worktree-branch-naming",
            &Value::from(mode.clone()),
            choices(&[
                ("static", t("Static prefix")),
                ("semantic", t("Semantic prefix")),
                ("custom", t("Custom instructions")),
            ]),
            160.,
            theme,
            cx,
            |this, value, cx| this.update(vec![("branchNamingMode", value)], cx),
        ))
        .render(theme)];
    if mode == "static" {
        let prefix = view.str("branchNamePrefix", cx);
        let field = view.text_field(
            "branch-prefix",
            &prefix,
            t("No prefix"),
            Some(234.),
            window,
            cx,
            |this, text, cx| this.update(vec![("branchNamePrefix", Value::from(text))], cx),
        );
        branches.push(
            Row::new(t("Branch prefix"))
                .description(t(
                    "For example, t3 or t3/ produces t3/add-search. Leave empty for no prefix.",
                ))
                .reset(view.reset_for("branch-prefix", "branchNamePrefix", theme, cx))
                .control(div().h(dp(32.)).flex().items_center().child(field))
                .render(theme),
        );
    }
    if mode == "custom" {
        let instructions = view.str("branchNameInstructions", cx);
        let field = view.text_field(
            "branch-instructions",
            &instructions,
            t("Use julius/ followed by the issue ID and a short description."),
            None,
            window,
            cx,
            |this, text, cx| this.update(vec![("branchNameInstructions", Value::from(text))], cx),
        );
        branches.push(
            Row::new(t("Branch naming instructions"))
                .description(
                    t("Appended to the naming prompt. The model returns the complete branch name; no prefix or suffix is added."),
                )
                .reset(view.reset_for("branch-instructions", "branchNameInstructions", theme, cx))
                .children(div().pt_3().pb_2().child(field))
                .render(theme),
        );
    }

    // `WorktreeCleanupSettings`: a notice where an environment lacks storage cleanup.
    let cleanup = if view.capability("storageCleanup", cx) {
        page_section(
            "storage-worktrees",
            t("Cleanup"),
            vec![super::maintenance::worktree_cleanup_rows(view, theme, cx)],
            theme,
        )
    } else {
        widgets::section(
            "storage-worktrees",
            t("Cleanup"),
            None,
            None,
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(
                            t("Update the selected environments to use storage cleanup, or choose a machine that supports it."),
                        ),
                )
                .child(widgets::group(Vec::new(), theme).h(dp(2.))),
            theme,
        )
        .into_any_element()
    };

    vec![
        page_section("worktree-creation", t("Creation"), creation, theme),
        page_section("worktree-branches", t("Branches"), branches, theme),
        cleanup,
    ]
}
