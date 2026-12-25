//! Prompts put aside for later (`useComposerStash.ts`, `ComposerStashMenu.tsx`,
//! `ComposerStashBadge.tsx`). They are kept with the drafts, for every thread and machine.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext, Context, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, RenderImage, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Window, div, img, px,
};
use serde_json::{Value, json};

use super::draft_store::{Draft, DraftStore, Stashed, Stored, THREAD_LINK};
use super::{Composer, Tint, banner, notice_dismiss};
use crate::attachments::{self, MAX_ATTACHMENTS, Upload};
use crate::i18n::{counted, t};
use crate::prefs::dp;
use crate::session::{Outgoing, Selection};
use crate::theme::{Theme, radius_2xl, radius_xl};
use crate::toast::{Kind, Toast, show};
use crate::ui::icon;

/// `MAX_STASH_ENTRIES` and `SNIPPET_MAX_CHARS`.
const MAX_ENTRIES: usize = 100;
const SNIPPET: usize = 90;
/// `stash-pulse-row`, which ends at 85.7% of 1400ms.
const PULSE: Duration = Duration::from_millis(1200);
/// Longer than a keyboard waits before it repeats a held key.
const REPEAT: Duration = Duration::from_millis(800);

#[derive(Default)]
pub(super) struct Stash {
    open: bool,
    highlight: Option<String>,
    /// When a prompt was last put aside, while the badge still shows it.
    pulse: Option<Instant>,
    list: ScrollHandle,
    /// The entries' first pictures by file id; `None` while one is read.
    thumbnails: RefCell<HashMap<String, Option<Arc<RenderImage>>>>,
    /// A key that did something and may still be held.
    held: Option<(String, Instant)>,
}

fn snippet(entry: &Stored) -> String {
    let plain = crate::chips::plain_text(&entry.text, true);
    let words = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if !words.is_empty() {
        let mut letters = words.char_indices();
        return match letters.nth(SNIPPET) {
            Some((end, _)) => format!("{}…", words[..end].trim_end()),
            None => words,
        };
    }
    let images = entry.files.iter().filter(|file| file.image).count();
    let files = entry.files.len() - images;
    match (images, files) {
        (0, 0) => t("(empty)").into(),
        (0, n) => counted(n, "({n} file)", "({n} files)"),
        (n, 0) => counted(n, "({n} image)", "({n} images)"),
        _ => counted(images + files, "({n} attachment)", "({n} attachments)"),
    }
}

fn say(kind: Kind, title: &'static str, description: Option<String>, cx: &mut App) {
    let toast = Toast::new(kind, title);
    let toast = match description {
        Some(description) => toast.description(description),
        None => toast,
    };
    show(toast, cx);
}

impl Composer {
    /// `composer.stash`: puts the prompt aside; with nothing to put aside, brings the only entry
    /// back or opens the list.
    pub(super) fn stash_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.key_repeats("s") || self.elsewhere(window, cx) {
            return;
        }
        self.hold_key("s");
        if self.pending_question(cx).is_some() {
            self.toggle_stash(cx);
            return;
        }
        let attached = self.attached(cx);
        if attached.iter().any(|file| file.upload == Upload::Preparing) {
            let wait = t("Stash again once it finishes compressing.").to_owned();
            say(
                Kind::Info,
                t("Still compressing a pasted image."),
                Some(wait),
                cx,
            );
            return;
        }
        let written = self.input.read(cx).value().to_string();
        let kept = written.trim_end();
        // A chip at the end keeps the space that ends it.
        let text = match kept.ends_with(')') && kept.len() < written.len() {
            true => format!("{kept} "),
            false => kept.to_owned(),
        };
        if text.trim().is_empty() && attached.is_empty() {
            let only = match DraftStore::stash(cx)[..] {
                [(key, _)] => Some(key.to_owned()),
                _ => None,
            };
            match only.filter(|_| self.editing.is_none()) {
                Some(key) => self.restore_stashed(&key, window, cx),
                None => self.toggle_stash(cx),
            }
            return;
        }
        if DraftStore::stash_len(cx) >= MAX_ENTRIES {
            let full = tr!(
                "The stash holds {max} prompts. Restore or delete one to make room; the composer was left as-is.",
                max = MAX_ENTRIES
            );
            say(Kind::Warning, t("Stash is full"), Some(full), cx);
            return;
        }
        if self.editing.is_some() {
            self.stash_queued(&text, window, cx);
            return;
        }
        let files = attached.to_vec();
        let Some(key) = self.put_aside(&text, cx) else {
            return;
        };
        self.stash.remember(&files);
        // Before the text: its references leave with it, and would park their files.
        self.take_attachments(cx);
        for file in &files {
            self.discard(file, cx);
        }
        self.reply = None;
        self.terminal_contexts.clear();
        self.set_text("", window, cx);
        self.stashed(key, cx);
    }

    fn stashed(&mut self, key: String, cx: &mut Context<Self>) {
        self.stash.highlight = Some(key);
        self.stash.open = false;
        self.stash.pulse = Some(Instant::now());
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PULSE).await;
            let _ = this.update(cx, |this, cx| {
                this.stash.pulse.take_if(|pulse| pulse.elapsed() >= PULSE);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn put_aside(&self, text: &str, cx: &mut Context<Self>) -> Option<String> {
        let environment = self.session.read(cx).environment_id().map(str::to_owned);
        let files = self.attached(cx).to_vec();
        let draft = Draft {
            text,
            contexts: &self.terminal_contexts,
            reply: self.reply.as_ref(),
            files: &files,
            home: None,
            picks: None,
        };
        let stashed = Stashed {
            at: crate::time::iso_from_ms(crate::time::now_ms()),
            environment,
        };
        let key = DraftStore::put_aside(&draft, stashed, cx);
        if key.is_none() {
            say(Kind::Error, t("Could not stash this prompt"), None, cx);
        }
        key
    }

    /// Moves the queued message being edited; one with files or context stays in the queue.
    fn stash_queued(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let movable = self.attached(cx).is_empty()
            && self.terminal_contexts.is_empty()
            && (self.editing.as_ref()).is_some_and(|editing| !editing.saving && editing.is_plain());
        if !movable {
            return;
        }
        let Some(key) = self.put_aside(text, cx) else {
            return;
        };
        let Some(editing) = &mut self.editing else {
            return;
        };
        editing.saving = true;
        let (thread, fields) = (editing.thread.clone(), json!({ "runId": editing.run }));
        let composer = cx.entity().downgrade();
        let window = window.window_handle();
        self.session.update(cx, |session, cx| {
            session.thread_command(
                "queued-run.cancel",
                &thread,
                fields,
                cx,
                move |_, error, cx| {
                    cx.defer(move |cx| {
                        let _ = window.update(cx, |_, window, cx| {
                            composer.update(cx, |this, cx| match error {
                                None => {
                                    this.end_edit(false, window, cx);
                                    this.stashed(key, cx);
                                }
                                Some(error) => {
                                    DraftStore::take_stashed(&key, cx);
                                    if let Some(editing) = &mut this.editing {
                                        editing.saving = false;
                                    }
                                    let title = t("Could not move the queued message to the stash");
                                    say(Kind::Error, title, Some(error.clone()), cx);
                                }
                            })
                        });
                    });
                },
            );
        });
        cx.notify();
    }

    fn restore_stashed(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_question(cx).is_some() {
            let wait = t("Restore this prompt after the agent's question is answered.");
            say(Kind::Error, wait, None, cx);
            return;
        }
        let Some(entry) = (DraftStore::stash(cx).into_iter())
            .find(|(held, _)| *held == key)
            .map(|(_, entry)| entry.clone())
        else {
            return;
        };
        let here = self.session.read(cx).environment_id().map(str::to_owned);
        let elsewhere = (entry.stashed.as_ref())
            .is_some_and(|stashed| stashed.environment.is_some() && stashed.environment != here);
        if elsewhere && entry.text.contains(THREAD_LINK) {
            let advice = t("Restore this prompt in an environment that can read those threads.");
            say(
                Kind::Error,
                t("Stashed thread mentions belong to another environment"),
                Some(advice.into()),
                cx,
            );
            return;
        }
        let selection = self.session.read(cx).selection.clone();
        if selection == Selection::None {
            return;
        }
        let room = MAX_ATTACHMENTS.saturating_sub(self.attached(cx).len());
        let (mut files, mut images) = (Vec::new(), Vec::new());
        let (mut gone, mut left_out, mut lost) = (Vec::new(), Vec::new(), Vec::new());
        for stored in &entry.files {
            let context = stored.context_id();
            match DraftStore::attachment(stored, cx) {
                _ if files.len() + images.len() >= room => {
                    left_out.push(format!("'{}'", stored.name));
                    gone.push(context);
                }
                Some(file) if file.image => images.push(file),
                Some(file) => files.push(file),
                None => {
                    lost.push(format!("'{}'", stored.name));
                    gone.push(context);
                }
            }
        }
        DraftStore::take_stashed(key, cx);
        self.stash.open = false;
        let here = match &selection {
            Selection::Thread(id) => Some(id.as_str()),
            _ => None,
        };
        let message = Outgoing {
            text: super::draft_store::without_missing(entry.text, &gone),
            context: None,
            attachments: files,
            reply: (entry.reply).filter(|reply| reply["citation"]["threadId"].as_str() == here),
            fresh: false,
            compact: false,
            delivery: super::Delivery::Auto,
        };
        self.restore(&selection, &message, entry.contexts, window, cx);
        self.prepare_restored(images, window, cx);
        self.focus(window, cx);
        let mut reasons = Vec::new();
        if !left_out.is_empty() {
            reasons.push(tr!(
                "{names} could not be restored: the composer is at its {limit}-attachment limit.",
                names = left_out.join(", "),
                limit = MAX_ATTACHMENTS
            ));
        }
        if !lost.is_empty() {
            reasons.push(tr!(
                "{names} could not be read when this prompt was saved.",
                names = lost.join(", ")
            ));
        }
        if !reasons.is_empty() {
            let title = t("Some attachments were not restored");
            say(Kind::Warning, title, Some(reasons.join(" ")), cx);
        }
        cx.notify();
    }

    fn delete_stashed(&mut self, key: &str, cx: &mut Context<Self>) {
        let entries = DraftStore::stash(cx);
        let at = entries.iter().position(|(held, _)| *held == key);
        let next = at.and_then(|at| entries.get(at + 1).or(entries.get(at.checked_sub(1)?)));
        let next = next.map(|(key, _)| (*key).to_owned());
        DraftStore::take_stashed(key, cx);
        self.stash.highlight = next;
        cx.notify();
    }

    fn toggle_stash(&mut self, cx: &mut Context<Self>) {
        self.stash.open = !self.stash.open;
        self.stash.highlight = None;
        if self.stash.open {
            self.mentions.dismiss();
            self.read_thumbnails(cx);
        }
        cx.notify();
    }

    pub(super) fn close_stash(&mut self) {
        self.stash.open = false;
    }

    fn highlighted_stash(&self, cx: &App) -> Option<(usize, String, usize)> {
        let entries = DraftStore::stash(cx);
        let held = self.stash.highlight.as_deref();
        let at = (entries.iter()).position(|(key, _)| Some(*key) == held);
        let at = at.unwrap_or(0);
        let (key, _) = entries.get(at)?;
        Some((at, (*key).to_owned(), entries.len()))
    }

    /// The open list's keys, ahead of the editor's.
    pub(super) fn stash_key(
        &mut self,
        keystroke: &gpui_kit::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = keystroke.key.as_str();
        if matches!(key, "enter" | "backspace") && self.key_repeats(key) {
            return true;
        }
        if !self.stash.open || self.mentions.open() {
            return false;
        }
        let modifiers = keystroke.modifiers;
        match key {
            "escape" => self.stash.open = false,
            "up" | "down" if !modifiers.modified() => {
                let Some((at, _, count)) = self.highlighted_stash(cx) else {
                    return false;
                };
                let next = (at + if key == "down" { 1 } else { count - 1 }) % count;
                let key = DraftStore::stash(cx)
                    .get(next)
                    .map(|(key, _)| (*key).to_owned());
                self.stash.highlight = key;
                self.stash.list.scroll_to_item(next);
            }
            "enter" if !modifiers.modified() => {
                let Some((_, entry, _)) = self.highlighted_stash(cx) else {
                    return false;
                };
                self.hold_key(key);
                self.restore_stashed(&entry, window, cx);
            }
            "backspace" if modifiers.secondary(cx) && !modifiers.shift && !modifiers.alt => {
                let Some((_, entry, _)) = self.highlighted_stash(cx) else {
                    return false;
                };
                self.hold_key(key);
                self.delete_stashed(&entry, cx);
            }
            _ => return false,
        }
        cx.notify();
        true
    }

    fn hold_key(&mut self, key: &str) {
        self.stash.held = Some((key.to_owned(), Instant::now()));
    }

    /// Whether `key` comes from a key held since it last did something (`suppressHeldKey`).
    fn key_repeats(&mut self, key: &str) -> bool {
        let held = self.stash.held.as_mut();
        let Some((_, last)) = held.filter(|(held, last)| held == key && last.elapsed() < REPEAT)
        else {
            return false;
        };
        *last = Instant::now();
        true
    }

    pub(super) fn key_released(&mut self) {
        self.stash.held = None;
    }

    /// Another text field has the focus.
    fn elsewhere(&self, window: &Window, cx: &App) -> bool {
        let stack = window.context_stack();
        !self.is_focused(window, cx) && stack.iter().any(|context| context.contains("Input"))
    }

    /// Reads the first pictures of every entry, off the main thread.
    fn read_thumbnails(&mut self, cx: &mut Context<Self>) {
        let mut wanted = Vec::new();
        {
            let mut known = self.stash.thumbnails.borrow_mut();
            for (_, entry) in DraftStore::stash(cx) {
                for file in entry.files.iter().filter(|file| file.image).take(3) {
                    if !known.contains_key(&file.id) {
                        known.insert(file.id.clone(), None);
                        wanted.push((file.id.clone(), DraftStore::source(&file.path, cx)));
                    }
                }
            }
        }
        if wanted.is_empty() {
            return;
        }
        cx.spawn(async move |this, cx| {
            for (id, source) in wanted {
                let picture = cx
                    .background_spawn(async move { attachments::thumbnail(source) })
                    .await;
                let shown = this.update(cx, |this, cx| {
                    this.stash.thumbnails.borrow_mut().insert(id, picture);
                    cx.notify();
                });
                if shown.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// The badge at the right over the card.
    pub(super) fn stash_badge(&self, theme: &Theme, cx: &Context<Self>) -> Option<AnyElement> {
        let count = DraftStore::stash_len(cx);
        if count == 0 {
            return None;
        }
        let open = self.stash.open && !self.mentions.open();
        let pulse = self.stash.pulse.filter(|pulse| pulse.elapsed() < PULSE);
        let ink = match open || pulse.is_some() {
            true => theme.foreground,
            false => theme.muted_foreground,
        };
        let (hover, over) = (theme.foreground.opacity(0.05), theme.foreground);
        let number = div()
            .flex()
            .flex_none()
            .min_w(dp(24.))
            .justify_center()
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(match pulse {
                Some(_) => theme.primary,
                None => theme.muted_foreground,
            })
            .child(count.to_string());
        let number = match pulse.filter(|_| !cx.reduce_motion()) {
            Some(at) => number
                .relative()
                .with_animation(
                    SharedString::from(format!("stash-count-{at:?}")),
                    Animation::new(Duration::from_millis(180))
                        .with_easing(crate::toast::cubic_bezier(0., 0., 0.58, 1.)),
                    |number, shown| number.opacity(shown).top(dp(2. * (1. - shown))),
                )
                .into_any_element(),
            None => number.into_any_element(),
        };
        let tint = Tint::none(theme);
        let badge = banner(tint.edge, tint.surface).flex_none().ml_0().child(
            div()
                .id("stash-badge")
                .flex()
                .items_center()
                .gap_1()
                .h(dp(24.))
                .rounded(radius_xl())
                .text_color(ink)
                .when(!open, |row| {
                    row.cursor_pointer()
                        .hover(move |style| style.bg(hover).text_color(over))
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                            window.prevent_default();
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_stash(cx)))
                })
                .child(glyph("bookmark", theme))
                .child(t("Stash"))
                .child(number),
        );
        Some(badge.into_any_element())
    }

    /// The list of everything put aside, over the card like the trigger menu.
    pub(super) fn stash_drawer(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !self.stash.open || self.mentions.open() {
            return None;
        }
        let entries = DraftStore::stash(cx);
        let count = entries.len();
        let highlight = self.highlighted_stash(cx).map(|(at, _, _)| at);
        let now = crate::time::now();
        let hover = theme.foreground.opacity(0.05);
        let header = div()
            .id("close-stash")
            .flex()
            .items_center()
            .gap_1()
            .min_h(dp(24.))
            .rounded(radius_xl())
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.close_stash();
                cx.notify();
            }))
            .child(glyph("bookmark", theme))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(theme.muted_foreground)
                    .child(t("Stash")),
            )
            .child(
                div()
                    .flex()
                    .min_w(dp(24.))
                    .justify_center()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .child(count.to_string()),
            )
            .child(
                div()
                    .flex()
                    .size(dp(24.))
                    .items_center()
                    .justify_center()
                    .child(icon("chevron-down", dp(14.), theme.muted_foreground)),
            );
        let rows: Vec<AnyElement> = (entries.iter().enumerate())
            .map(|(at, (key, entry))| {
                self.stash_row(at, key, entry, highlight == Some(at), now, theme, cx)
            })
            .collect();
        let list = if rows.is_empty() {
            let shortcut = crate::keybindings::shortcut("composer.stash", "mod+s", cx);
            let press = shortcut.map(|spec| {
                tr!(
                    "Press {} with a prompt in the composer to stash it.",
                    _ = crate::keybindings::label(&spec)
                )
            });
            let empty = t("Nothing stashed yet.");
            div()
                .min_h(dp(20.))
                .pl(dp(28.))
                .text_color(theme.muted_foreground)
                .child(match press {
                    Some(press) => format!("{empty} {press}"),
                    None => empty.to_owned(),
                })
                .into_any_element()
        } else {
            let height = (f32::from(window.viewport_size().height) * 0.4).min(f32::from(dp(384.)));
            div()
                .relative()
                .child(
                    div()
                        .id("stash-list")
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .max_h(px(height))
                        .overflow_y_scroll()
                        .track_scroll(&self.stash.list)
                        .children(rows),
                )
                .child(crate::ui::scroll_fades(
                    &self.stash.list,
                    24.,
                    theme.composer,
                ))
                .into_any_element()
        };
        let tint = Tint::none(theme);
        Some(
            div()
                .absolute()
                .bottom_0()
                .left_0()
                .right_0()
                .child(
                    banner(tint.edge, tint.surface)
                        .occlude()
                        .rounded_t(radius_2xl())
                        .pt_1()
                        .pb(dp(4. + 17.))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.close_stash();
                            cx.notify();
                        }))
                        .child(header)
                        .child(list),
                )
                .into_any_element(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn stash_row(
        &self,
        at: usize,
        key: &str,
        entry: &Stored,
        highlighted: bool,
        now: i64,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let text = snippet(entry);
        let files = entry.files.iter().filter(|file| !file.image).count();
        let known = self.stash.thumbnails.borrow();
        let pictures: Vec<_> = (entry.files.iter())
            .filter(|file| file.image)
            .take(3)
            .enumerate()
            .map(|(index, file)| {
                let frame = div()
                    .flex_none()
                    .size(dp(16.))
                    .when(index > 0, |frame| frame.ml(dp(-6.)))
                    .rounded(dp(4.))
                    .border_1()
                    .border_color(theme.border.opacity(0.7))
                    .bg(theme.composer)
                    .overflow_hidden();
                match known.get(&file.id).cloned().flatten() {
                    Some(picture) => {
                        frame.child(img(picture).size_full().object_fit(ObjectFit::Cover))
                    }
                    None => frame,
                }
            })
            .collect();
        let age = (entry.stashed.as_ref())
            .map(|stashed| crate::time::relative_ago(&stashed.at, now))
            .unwrap_or_default();
        let (over, restore, delete) = (key.to_owned(), key.to_owned(), key.to_owned());
        div()
            .id(("stash", at))
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .min_h(dp(20.))
            .rounded(dp(6.))
            .cursor_pointer()
            .when(highlighted, |row| row.bg(theme.accent))
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.stash.highlight.as_ref() != Some(&over) {
                    this.stash.highlight = Some(over.clone());
                    cx.notify();
                }
            }))
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.restore_stashed(&restore, window, cx);
            }))
            .child(glyph("file-text", theme))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.foreground.opacity(0.8))
                    .child(text),
            )
            .when(!pictures.is_empty(), |row| {
                row.child(div().flex().flex_none().items_center().children(pictures))
            })
            .when(files > 0, |row| {
                row.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_1()
                        .text_color(theme.muted_foreground)
                        .child(icon("file", dp(12.), theme.muted_foreground))
                        .child(files.to_string()),
                )
            })
            .child(
                div()
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .child(age),
            )
            .child(
                notice_dismiss("delete-stashed", t("Delete stashed prompt"), theme)
                    .rounded(crate::theme::radius())
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                        window.prevent_default();
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.delete_stashed(&delete, cx);
                    })),
            )
            .into_any_element()
    }
}

impl Stash {
    fn remember(&self, files: &[attachments::Attachment]) {
        let mut known = self.thumbnails.borrow_mut();
        for file in files.iter().filter(|file| file.thumbnail.is_some()) {
            known.insert(file.id.clone(), file.thumbnail.clone());
        }
    }
}

fn glyph(name: &str, theme: &Theme) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .w(dp(24.))
        .items_center()
        .justify_center()
        .child(icon(name, dp(12.), theme.muted_foreground))
}

/// Whether a queued message has nothing but text.
pub(super) fn is_plain(message: &Outgoing) -> bool {
    let records = message.context.as_ref().map(|context| &context["records"]);
    message.attachments.is_empty()
        && message.reply.is_none()
        && (records.and_then(Value::as_array)).is_none_or(Vec::is_empty)
}
