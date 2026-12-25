//! "Commit changes" (`GitActionsControl.tsx`): the changed files, which of them to commit, and
//! the message.

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable as _,
    FontWeight, InteractiveElement, IntoElement, ParentElement, Render, ScrollHandle,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
use serde_json::{Value, json};
use t3_client::StreamEvent;

use super::ThreadDetails;
use super::git::Run;
use super::git_logic::Action;
use crate::branch_toolbar::VcsStatus;
use crate::bridge::{self, Pump};
use crate::dialog::{self, Dismissed};
use crate::diff::view::compact_count;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::settings::pages::pairing_link::checkbox;
use crate::settings::widgets;
use crate::theme::{Theme, radius};
use crate::ui::{Tipped, icon, theme};

pub struct CommitDialog {
    session: Entity<Session>,
    details: Entity<ThreadDetails>,
    /// The project's name (`target.name`).
    name: String,
    folder: String,
    status: VcsStatus,
    error: Option<String>,
    stream: Option<(Pump, Task<()>)>,
    editing: bool,
    message: Entity<TextareaState>,
    scroll: ScrollHandle,
    /// Cancel, "Commit on new branch" and Commit.
    stops: [FocusHandle; 3],
    _events: Subscription,
}

impl EventEmitter<Dismissed> for CommitDialog {}

struct File {
    path: String,
    insertions: u64,
    deletions: u64,
}

impl CommitDialog {
    pub fn new(
        session: Entity<Session>,
        details: Entity<ThreadDetails>,
        folder: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let typed = details.update(cx, |details, _| {
            details.runner.draft_in(&folder);
            std::mem::take(&mut details.runner.message)
        });
        let message = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 12)
                .default_value(typed)
        });
        let events = cx.subscribe(&message, |_, _, _: &InputEvent, cx| cx.notify());
        let stops = [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()];
        let focus = message.focus_handle(cx);
        window.focus(&focus, cx);
        let repository = details.read(cx).repository_name(&folder, cx);
        let name = repository.unwrap_or_else(|| {
            let session = session.read(cx);
            let project = session.current_project(cx);
            let mut projects = session.shell.projects.iter();
            projects
                .find(|candidate| Some(&candidate.id) == project.as_ref())
                .map(|project| project.title.clone())
                .unwrap_or_default()
        });
        let mut this = Self {
            session,
            details,
            name,
            folder,
            status: VcsStatus::default(),
            error: None,
            stream: None,
            editing: false,
            message,
            scroll: ScrollHandle::new(),
            stops,
            _events: events,
        };
        this.follow(cx);
        this
    }

    /// The status with its files, which the card's own stream leaves out.
    fn follow(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        let Some(client) = self.session.read(cx).client().cloned() else {
            self.error = Some("Not connected.".into());
            return;
        };
        let input = json!({"cwd": self.folder, "omitWorkingTreeFiles": false});
        let stream = match client.stream::<Value>("subscribeVcsStatus", input) {
            Ok(stream) => stream,
            Err(error) => {
                self.error = Some(error.to_string());
                return;
            }
        };
        let (pump, mut rx) = bridge::pump(stream);
        let task = cx.spawn(async move |this, cx| {
            while let Some(batch) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    for event in batch {
                        match event {
                            Ok(StreamEvent::Item(event)) => {
                                this.status.apply(&event);
                                this.error = None;
                            }
                            Ok(StreamEvent::Resubscribed) => {}
                            Err(error) => this.error = Some(error.to_string()),
                        }
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        self.stream = Some((pump, task));
    }

    fn files(&self) -> Vec<File> {
        let local = self.status.local.as_ref();
        let files = local.and_then(|local| local["workingTree"]["files"].as_array());
        files
            .into_iter()
            .flatten()
            .filter_map(|file| {
                Some(File {
                    path: file["path"].as_str()?.to_owned(),
                    insertions: file["insertions"].as_u64().unwrap_or_default(),
                    deletions: file["deletions"].as_u64().unwrap_or_default(),
                })
            })
            .collect()
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.details.update(cx, |details, _| {
            details.runner.message.clear();
            details.runner.excluded.clear();
        });
        cx.emit(Dismissed);
    }

    fn submit(&mut self, feature_branch: bool, cx: &mut Context<Self>) {
        let files = self.files();
        let excluded = self.details.read(cx).runner.excluded.clone();
        let picked: Vec<String> = files
            .iter()
            .filter(|file| !excluded.contains(&file.path))
            .map(|file| file.path.clone())
            .collect();
        if picked.is_empty() || self.error.is_some() {
            return;
        }
        let branch = self.status.local.as_ref().and_then(|local| {
            let name = local["refName"].as_str()?;
            Some(name.to_owned())
        });
        let run = Run {
            message: self.message.read(cx).value().trim().to_owned(),
            files: (picked.len() != files.len()).then_some(picked),
            feature_branch,
            expected_branch: branch,
            ..Run::new(Action::Commit, self.folder.clone())
        };
        self.details
            .update(cx, |details, cx| details.start(run, cx));
        cx.emit(Dismissed);
    }

    fn set_excluded(&mut self, paths: Vec<String>, excluded: bool, cx: &mut Context<Self>) {
        self.details.update(cx, |details, _| {
            for path in paths {
                if excluded {
                    details.runner.excluded.insert(path);
                } else {
                    details.runner.excluded.remove(&path);
                }
            }
        });
        cx.notify();
    }

    fn file_list(&self, files: &[File], theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let excluded = self.details.read(cx).runner.excluded.clone();
        let root = self.status.local.as_ref().and_then(|local| {
            let root = local["workingTree"]["rootPath"].as_str()?;
            Some(root.trim_end_matches('/').to_owned())
        });
        let muted = theme.muted_foreground;
        // `text-diff-addition` and `text-diff-deletion`.
        let added = gpui_kit::Hsla::from(gpui_kit::rgb(0x00_bc_7d));
        let removed = theme.destructive;
        let count = |sign: char, value: u64| {
            format!(
                "{sign}{}",
                compact_count(usize::try_from(value).unwrap_or(usize::MAX))
            )
        };
        let hover = theme.accent.opacity(0.5);
        let rows = files.iter().enumerate().map(|(index, file)| {
            let out = excluded.contains(&file.path);
            let path = file.path.clone();
            let toggled = path.clone();
            let target = root.as_ref().map(|root| format!("{root}/{path}"));
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .rounded(dp(6.))
                .hover(move |style| style.bg(hover))
                .when(self.editing, |row| {
                    row.child(
                        div()
                            .id(("commit-include", index))
                            .cursor_pointer()
                            .child(checkbox(!out, false, theme))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_excluded(vec![toggled.clone()], !out, cx);
                            })),
                    )
                })
                .child(
                    div()
                        .id(("commit-file", index))
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .when_some(target, |row, target| {
                            row.cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let target = target.clone();
                                    this.session.update(cx, |session, cx| {
                                        session.open_in_editor(target, cx);
                                    });
                                }))
                        })
                        .child(
                            div()
                                .id("path")
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_ellipsis_start()
                                .when(out, |name| name.text_color(muted))
                                .tip(path.clone())
                                .child(path),
                        )
                        .child(if out {
                            div().flex_none().text_color(muted).child(t("Excluded"))
                        } else {
                            div()
                                .flex()
                                .flex_none()
                                .child(div().text_color(added).child(count('+', file.insertions)))
                                .child(div().text_color(muted).child("\u{a0}/\u{a0}"))
                                .child(div().text_color(removed).child(count('-', file.deletions)))
                        }),
                )
        });
        let picked = files.iter().filter(|file| !excluded.contains(&file.path));
        let (insertions, deletions) = picked.fold((0, 0), |(plus, minus), file| {
            (plus + file.insertions, minus + file.deletions)
        });
        let (fill, ring) = if theme.is_dark() {
            let white = gpui_kit::white();
            (white.opacity(0.025), white.opacity(0.05))
        } else {
            (theme.card, gpui_kit::black().opacity(0.05))
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .font_family(crate::prefs::mono_font())
            .child(
                div()
                    .relative()
                    .h(dp(176.))
                    .rounded(radius())
                    .border_1()
                    .border_color(ring)
                    .bg(fill)
                    .group("commit-files")
                    .child(
                        div()
                            .id("commit-files")
                            .size_full()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .p(dp(3.))
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .children(rows),
                    )
                    .child(crate::ui::scrollbar(&self.scroll, "commit-files", theme)),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .child(div().text_color(added).child(count('+', insertions)))
                    .child(div().text_color(muted).child("/"))
                    .child(div().text_color(removed).child(count('-', deletions))),
            )
            .into_any_element()
    }
}

impl Render for CommitDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let muted = theme.muted_foreground;
        let files = self.files();
        let local = self.status.local.clone();
        let loading = local.is_none() && self.error.is_none();
        let excluded = self.details.read(cx).runner.excluded.clone();
        let picked = files.iter().filter(|f| !excluded.contains(&f.path)).count();
        let all = picked == files.len();
        let none = picked == 0;
        let branch = local.as_ref().and_then(|local| local["refName"].as_str());
        let default_ref = local
            .as_ref()
            .is_some_and(|local| local["isDefaultRef"] == true);
        let (fill, ring) = if theme.is_dark() {
            let white = gpui_kit::white();
            (white.opacity(0.035), white.opacity(0.05))
        } else {
            // zinc-25
            (
                gpui_kit::rgb(0xfcfcfc).into(),
                gpui_kit::black().opacity(0.05),
            )
        };
        let label = |text: &'static str| div().w(px(47.)).flex_none().text_color(muted).child(text);
        let paths: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
        let heading = div()
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(self.editing && !files.is_empty(), |heading| {
                        heading.child(
                            div()
                                .id("commit-include-all")
                                .cursor_pointer()
                                .child(if all || none {
                                    checkbox(all, false, &theme)
                                } else {
                                    mixed_checkbox(&theme)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_excluded(paths.clone(), all, cx);
                                })),
                        )
                    })
                    .child(div().text_color(muted).child(t("Files")))
                    .when(!all && !self.editing, |heading| {
                        let of = tr!(
                            "({selected} of {total})",
                            selected = picked,
                            total = files.len()
                        );
                        heading.child(div().text_color(muted).child(of))
                    }),
            )
            .when(!files.is_empty(), |heading| {
                heading.child(
                    widgets::ghost_button(
                        "commit-edit",
                        None,
                        Some(
                            if self.editing {
                                t("Done")
                            } else {
                                crate::i18n::meaning(0xb0d6_a54d_a63a_a886, "Edit")
                            }
                            .into(),
                        ),
                        24.,
                        &theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.editing = !this.editing;
                        cx.notify();
                    })),
                )
            });
        let list = if loading {
            div()
                .py_2()
                .child(icon("loader-circle", dp(16.), muted))
                .into_any_element()
        } else if let Some(error) = &self.error {
            let red = theme.destructive;
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px_3()
                .py_2()
                .rounded(radius())
                .border_1()
                .border_color(red.opacity(0.2))
                .bg(red.opacity(0.05))
                .text_xs()
                .text_color(red)
                .child(div().min_w_0().child(error.clone()))
                .child(
                    widgets::outline_button("commit-retry", None, t("Retry"), true, &theme)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.follow(cx);
                            cx.notify();
                        })),
                )
                .into_any_element()
        } else if files.is_empty() {
            div()
                .font_weight(FontWeight::MEDIUM)
                .child("none")
                .into_any_element()
        } else {
            self.file_list(&files, &theme, cx)
        };
        let summary = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .rounded(dp(12.))
            .border_1()
            .border_color(ring)
            .bg(fill)
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.foreground)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div().flex().gap_2().child(label(t("Folder"))).child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .child(self.name.clone()),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(label(t("Branch")))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(branch.unwrap_or(t("(detached HEAD)")).to_owned()),
                            )
                            .when(default_ref, |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .text_color(theme.warning)
                                        .child(t("Default branch")),
                                )
                            }),
                    ),
            )
            .child(div().flex().flex_col().gap_1().child(heading).child(list));
        let message = self.message.read(cx);
        let focused = message.focus_handle(cx).is_focused(window);
        let empty = message.value().is_empty();
        let state = self.message.clone();
        let field = textarea_box(focused, &theme)
            .when(empty, |field| {
                field.child(crate::ui::textarea_hint(
                    t("Leave empty to auto-generate"),
                    9.,
                    3.,
                    &theme,
                ))
            })
            .child(crate::ui::resizable(
                "commit-message-resize",
                (64., 400.),
                move |height| {
                    Textarea::new(&state)
                        .appearance(false)
                        .small()
                        .px(px(1.))
                        .py(px(1.))
                        .min_h(dp(64.))
                        .when_some(height, Textarea::h)
                        .into_any_element()
                },
            ));
        let body = div().flex().flex_col().gap_4().child(summary).child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(t("Commit message (optional)")),
                )
                .child(field),
        );
        let footer = dialog::bare_footer()
            .child(
                dialog::cancel_button(true, &self.stops[0], &theme)
                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
            )
            .child(
                dialog::outline_button(
                    true,
                    "commit-new-branch",
                    t("Commit on new branch"),
                    &self.stops[1],
                    &theme,
                )
                .when(none, |button| button.opacity(0.64).cursor_default())
                .when(!none, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| this.submit(true, cx)))
                }),
            )
            .child(
                dialog::submit_button(
                    true,
                    crate::i18n::meaning(0xe970_81b5_4486_4b59, "Commit"),
                    none,
                    &self.stops[2],
                    &theme,
                )
                .when(!none, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| this.submit(false, cx)))
                }),
            );
        let close = cx.entity().downgrade();
        dialog::Frame {
            id: "commit-dialog",
            width: 512.,
            title: t("Commit changes").into(),
            description: Some(
                t("Review and confirm your commit. Leave the message blank to auto-generate one.")
                    .into(),
            ),
            bare_footer: true,
            stops: vec![
                self.message.read(cx).focus_handle(cx),
                self.stops[0].clone(),
                self.stops[1].clone(),
                self.stops[2].clone(),
            ],
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = close.update(cx, CommitDialog::cancel);
        })
    }
}

/// The bordered box of a `Textarea`.
pub fn textarea_box(focused: bool, theme: &Theme) -> gpui_kit::Div {
    let field = div()
        .relative()
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .bg(widgets::field_bg(theme))
        .shadow(widgets::shadow_xs(theme))
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.foreground);
    if focused {
        widgets::focus_ring(field, theme)
    } else {
        field
    }
}

/// `Checkbox indeterminate`.
fn mixed_checkbox(theme: &Theme) -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_center()
        .size(dp(16.))
        .rounded(dp(4.))
        .bg(theme.primary)
        .child(icon("minus", dp(12.), theme.primary_foreground))
        .into_any_element()
}
