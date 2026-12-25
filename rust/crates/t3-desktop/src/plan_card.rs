//! A plan the agent proposes (`chat/ProposedPlanCard.tsx`): its title, its text cut short until it
//! is opened, and the menu that copies it, downloads it or saves it to the workspace.

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, FocusHandle,
    FontWeight, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Subscription, WeakEntity, Window, deferred,
    div, linear_color_stop, linear_gradient,
};
use icu_normalizer::DecomposingNormalizerBorrowed;
use serde_json::json;
use t3_client::t3_protocol::plan;
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::t3_protocol::thread::{TurnItem, TurnItemBody};

use crate::dialog::{self, Dismissed};
use crate::find::{Painting, Within};
use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::session::Session;
use crate::settings::widgets::{badge, field, focus_ring, outline_button, outline_button_with};
use crate::theme::radius_2xl;
use crate::timeline::plan_key;
use crate::toast::{Kind, Toast, show as toast};
use crate::ui::{icon, theme};
use crate::work_log::row::Place;

const COPIED_FOR: Duration = Duration::from_secs(2);
/// `max-h-104`.
const CUT_AT: f32 = 416.;
const SHOWN_LINES: usize = 10;
/// `MAX_PLAN_FILE_SEGMENT_BYTES`.
const MAX_NAME: usize = 240;

/// What a card keeps between two frames.
#[derive(Default)]
pub struct Kept {
    menu: bool,
    copied: bool,
    /// Where the plan was last saved to.
    path: Option<String>,
}

/// Opens the dialog that saves a plan as a file of the workspace.
#[derive(Clone)]
pub struct RequestSavePlan {
    server: ServerKey,
    root: String,
    name: String,
    contents: String,
    card: WeakEntity<Kept>,
}

impl EventEmitter<RequestSavePlan> for Session {}

pub fn markdown(item: &TurnItem) -> &str {
    match &item.body {
        TurnItemBody::ProposedPlan { markdown, .. } => markdown,
        _ => "",
    }
}

/// `foldSearchText`: accented Latin letters without their accents, in lower case.
fn folded(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for letter in text.chars() {
        let plain = match letter {
            'Đ' | 'đ' | 'Ð' | 'ð' => "d",
            'ß' | 'ẞ' => "ss",
            'Ł' | 'ł' => "l",
            'Ø' | 'ø' => "o",
            'Æ' | 'æ' => "ae",
            'Œ' | 'œ' => "oe",
            'Þ' | 'þ' => "th",
            'Ħ' | 'ħ' => "h",
            'ı' => "i",
            'ĸ' => "q",
            'Ŋ' | 'ŋ' => "n",
            'Ŧ' | 'ŧ' => "t",
            _ => "",
        };
        if !plain.is_empty() {
            out.push_str(plain);
            continue;
        }
        let parts: String = DecomposingNormalizerBorrowed::new_nfkd()
            .normalize_iter(std::iter::once(letter))
            .filter(|c| !matches!(c, '\u{300}'..='\u{36f}'))
            .collect();
        // Marks of other scripts are part of their letters.
        if parts.starts_with(|c: char| c.is_ascii_alphabetic()) || parts.is_empty() {
            out.push_str(&parts.to_lowercase());
        } else {
            out.extend(letter.to_lowercase());
        }
    }
    out
}

/// `buildProposedPlanMarkdownFilename`.
fn file_name(plan: &str) -> String {
    let title = plan::title(plan).unwrap_or_else(|| "plan".into());
    let mut slug = String::new();
    for letter in folded(&title).chars() {
        if letter.is_alphanumeric() {
            slug.push(letter);
        } else if !"`'\".,!?()[]{}\u{200b}\u{200c}\u{200d}\u{fe0e}\u{fe0f}".contains(letter)
            && !slug.is_empty()
            && !slug.ends_with('-')
        {
            slug.push('-');
        }
    }
    slug.truncate(slug.floor_char_boundary(MAX_NAME));
    let slug = slug.trim_end_matches('-');
    format!("{}.md", if slug.is_empty() { "plan" } else { slug })
}

fn is_long(plan: &str) -> bool {
    let lines = plan.replace("\r\n", "\n").split(['\n', '\r']).count();
    lines > 20 || plan.encode_utf16().count() > 900
}

/// Asks where to put the plan, and writes it there.
fn download(name: &str, contents: String, cx: &mut App) {
    let downloads = std::env::var_os("HOME")
        .map(|home| std::path::PathBuf::from(home).join("Downloads"))
        .unwrap_or_default();
    let prompt = cx.prompt_for_new_path(&downloads, Some(name));
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(target))) = prompt.await else {
            return;
        };
        if std::fs::write(target, contents).is_err() {
            cx.update(|cx| {
                toast(
                    Toast::new(Kind::Error, t("Could not download file"))
                        .description(t("Please try again.")),
                    cx,
                );
            });
        }
    })
    .detach();
}

fn copy(contents: String, card: &Entity<Kept>, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(contents));
    card.update(cx, |card, cx| {
        card.copied = true;
        cx.notify();
        cx.spawn(async move |card, cx| {
            cx.background_executor().timer(COPIED_FOR).await;
            let _ = card.update(cx, |card, cx| {
                card.copied = false;
                cx.notify();
            });
        })
        .detach();
    });
}

fn actions(plan: &str, card: &Entity<Kept>, place: &Place, cx: &mut App) -> AnyElement {
    let theme = &place.theme;
    let Kept { menu, copied, path } = card.read(cx);
    let (is_open, copied, path) = (*menu, *copied, path.clone());
    let ink = theme.foreground;
    let toggle = card.clone();
    let button = outline_button_with(
        "plan-actions",
        Some(icon("ellipsis", dp(16.), ink).into_any_element()),
        "",
        true,
        theme,
    )
    .w(dp(24.))
    .px_0()
    .gap_0()
    .tab_index(0)
    .focus_visible({
        let ring = dialog::focus_ring(theme);
        move |style| style.shadow(vec![ring])
    })
    .on_click(move |_, _, cx| {
        toggle.update(cx, |card, cx| {
            card.menu = !card.menu;
            cx.notify();
        });
    });
    let popup = is_open.then(|| {
        let close = card.clone();
        let close = move |cx: &mut App| {
            close.update(cx, |card, cx| {
                card.menu = false;
                cx.notify();
            });
        };
        let session = place.session.read(cx);
        let machine = session.machine(session.key);
        let root = place.model.read(cx).workspace_root.clone();
        let can_save = machine.may("filesystem:write") && !root.is_empty();
        let contents = format!("{}\n", plan.trim_end());
        let name = file_name(plan);
        let (copied_text, kept) = (contents.clone(), card.clone());
        let copy_row = menu::item(
            "plan-copy",
            if copied {
                t("Copied!")
            } else {
                t("Copy to clipboard")
            },
            theme,
        )
        .on_click({
            let close = close.clone();
            move |_, _, cx| {
                copy(copied_text.clone(), &kept, cx);
                close(cx);
            }
        });
        let download_row =
            menu::item("plan-download", t("Download as markdown"), theme).on_click({
                let (close, name, contents) = (close.clone(), name.clone(), contents.clone());
                move |_, _, cx| {
                    download(&name, contents.clone(), cx);
                    close(cx);
                }
            });
        let request = RequestSavePlan {
            server: session.key,
            root,
            name: path.unwrap_or(name),
            contents,
            card: card.downgrade(),
        };
        let save_row = if can_save {
            let (close, session) = (close.clone(), place.session.clone());
            menu::item("plan-save", t("Save to workspace"), theme)
                .on_click(move |_, _, cx| {
                    close(cx);
                    session.update(cx, |_, cx| cx.emit(request.clone()));
                })
                .into_any_element()
        } else {
            menu::disabled_row(t("Save to workspace"), theme)
        };
        deferred(
            div().absolute().top(dp(28.)).right_0().child(
                menu::surface(theme)
                    .id("plan-menu")
                    .whitespace_nowrap()
                    .occlude()
                    .on_mouse_down_out(move |_, _, cx| close(cx))
                    .child(copy_row)
                    .child(download_row)
                    .child(save_row),
            ),
        )
        .with_priority(1)
    });
    div()
        .relative()
        .flex_none()
        .child(button)
        .children(popup)
        .into_any_element()
}

/// The card. `painting`: what find marks while it is open.
pub fn render(
    item: &TurnItem,
    is_open: bool,
    painting: Option<&Rc<Painting>>,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = &place.theme;
    let plan = markdown(item);
    let entry = crate::find::entry_id(item);
    let id = format!("plan-{}", item.base.id);
    let card = window.use_keyed_state(SharedString::from(id.clone()), cx, |_, _| Kept::default());
    let title = plan::title(plan).unwrap_or_else(|| t("Proposed plan").into());
    let (marks, before) =
        painting.map_or_else(Default::default, |painting| painting.in_line(entry, &title));
    let is_long = is_long(plan);
    let is_cut = is_long && !is_open;
    let shown = if is_cut && painting.is_none() {
        plan::preview(plan, SHOWN_LINES)
    } else {
        plan::displayed(plan)
    };
    let (state, message) = crate::find::message_text(
        &id,
        &shown,
        entry,
        before,
        painting,
        None,
        |_, _| None,
        window,
        cx,
    );
    let text = Within::new(
        message,
        crate::thread_view::dress(gpui_kit::base::TextView::new(&state), &shown, theme)
            .markdown_extensions(crate::code_block::extensions())
            .table_actions(crate::table_copy::actions),
    );
    let fade = is_cut.then(|| {
        let part = |from: f32, to: f32| {
            div().h(dp(48.)).bg(linear_gradient(
                180.,
                linear_color_stop(theme.card.opacity(from), 0.),
                linear_color_stop(theme.card.opacity(to), 1.),
            ))
        };
        div()
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .child(part(0., 0.8))
            .child(part(0.8, 0.95))
    });
    let expand = is_long.then(|| {
        let (key, model) = (plan_key(item), place.model.clone());
        let label = if is_open {
            t("Collapse plan")
        } else {
            t("Expand plan")
        };
        let ring = dialog::focus_ring(theme);
        div().mt_4().flex().justify_center().child(
            outline_button("plan-expand", None, label, false, theme)
                .tab_index(0)
                .focus_visible(move |style| style.shadow(vec![ring]))
                .on_click(move |_, _, cx| {
                    model.update(cx, |model, cx| model.toggle(key.clone(), cx));
                }),
        )
    });
    div()
        .id(SharedString::from(id))
        .rounded(radius_2xl())
        .border_1()
        .border_color(theme.border.opacity(0.8))
        .bg(theme.card.opacity(0.7))
        .p(dp(20.))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            badge(
                                crate::i18n::meaning(0xaa77_7039_f667_dfd0, "Plan"),
                                theme.foreground,
                                theme.muted,
                            )
                            .h(dp(18.))
                            .px(dp(4.)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(StyledText::new(title).with_highlights(marks)),
                        ),
                )
                .child(actions(plan, &card, place, cx)),
        )
        .child(
            div()
                .mt_4()
                .child(
                    div()
                        .relative()
                        .text_sm()
                        .line_height(dp(22.75))
                        .when(is_cut, |text| text.max_h(dp(CUT_AT)).overflow_hidden())
                        .child(text)
                        .children(fade),
                )
                .children(expand),
        )
        .into_any_element()
}

/// `SavePlanToWorkspaceForm`.
pub struct SaveDialog {
    session: Entity<Session>,
    request: RequestSavePlan,
    path: Entity<InputState>,
    saving: bool,
    /// Cancel and Save.
    stops: [FocusHandle; 2],
    _events: Subscription,
}

impl EventEmitter<Dismissed> for SaveDialog {}

impl SaveDialog {
    pub fn new(
        session: Entity<Session>,
        request: RequestSavePlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(file_name(&request.contents))
                .default_value(request.name.clone())
        });
        path.update(cx, |path, cx| path.focus(window, cx));
        let events = cx.subscribe(&path, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.save(cx);
            }
        });
        Self {
            session,
            request,
            path,
            saving: false,
            stops: [cx.focus_handle(), cx.focus_handle()],
            _events: events,
        }
    }

    fn may_save(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        session.machine(self.request.server).may("filesystem:write")
    }

    fn close(&self, cx: &mut Context<Self>) {
        if !self.saving {
            cx.emit(Dismissed);
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if self.saving || !self.may_save(cx) {
            return;
        }
        let typed = self.path.read(cx).value().to_string();
        let path = typed.trim().to_owned();
        if path.is_empty() {
            toast(Toast::new(Kind::Warning, t("Enter a workspace path")), cx);
            return;
        }
        let _ = self
            .request
            .card
            .update(cx, |card, _| card.path = Some(typed));
        self.saving = true;
        cx.notify();
        let input = json!({
            "cwd": self.request.root,
            "relativePath": path,
            "contents": self.request.contents,
        });
        let session = self.session.read(cx);
        let answer = session.send_request(self.request.server, "projects.writeFile", input);
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.saving = false;
                match answer {
                    Ok(saved) => {
                        let path = saved["relativePath"].as_str().unwrap_or(&path).to_owned();
                        toast(
                            Toast::new(Kind::Success, t("Plan saved to workspace"))
                                .description(path),
                            cx,
                        );
                        cx.emit(Dismissed);
                    }
                    Err(error) => toast(
                        Toast::new(Kind::Error, t("Could not save plan")).description(error),
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for SaveDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let focus = gpui_kit::Focusable::focus_handle(self.path.read(cx), cx);
        let input = field(&theme, None)
            .h(dp(32.))
            .px(dp(11.))
            .w_full()
            .when(focus.is_focused(window), |frame| focus_ring(frame, &theme))
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.path)
                        .appearance(false)
                        .disabled(self.saving)
                        .px_0()
                        .h(dp(30.)),
                ),
            );
        let body = div()
            .flex()
            .flex_col()
            .gap(dp(6.))
            .child(
                div()
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(t("Workspace path")),
            )
            .child(input);
        let [cancel, confirm] = &self.stops;
        let may_save = self.may_save(cx) && !self.saving;
        let footer = dialog::footer(&theme)
            .child(
                dialog::cancel_button(true, cancel, &theme)
                    .when(self.saving, |button| button.opacity(0.64).cursor_default())
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                dialog::submit_button(
                    true,
                    if self.saving {
                        t("Saving...")
                    } else {
                        t("Save")
                    },
                    !may_save,
                    confirm,
                    &theme,
                )
                .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            );
        let close = cx.weak_entity();
        dialog::Frame {
            id: "save-plan-dialog",
            width: 576.,
            title: t("Save plan to workspace").into(),
            description: Some(tr!("Enter a path relative to {}.", _ = self.request.root).into()),
            stops: vec![focus, cancel.clone(), confirm.clone()],
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = close.update(cx, |this, cx| this.close(cx));
        })
    }
}

#[cfg(test)]
mod tests {
    use super::file_name;

    #[test]
    fn a_plan_is_named_after_its_title() {
        assert_eq!(
            file_name("# Přidat \"Łódź\" & Straße, v2!\n\nText"),
            "pridat-lodz-strasse-v2.md"
        );
        assert_eq!(file_name("# Йога 計画\n"), "йога-計画.md");
        assert_eq!(file_name("No heading"), "plan.md");
    }
}
