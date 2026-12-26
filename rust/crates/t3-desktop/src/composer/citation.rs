//! Quotes in the prompt and the comment written on one (`ComposerCitationNodeView`,
//! `AssistantCitationChip.tsx`, `AssistantCitationCommentEditor.tsx`).

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Bounds, Context, Entity, FocusHandle,
    InteractiveElement as _, IntoElement as _, MouseButton, MouseDownEvent, ParentElement as _,
    Pixels, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity,
    Window, anchored, deferred, div, point, px,
};

use super::{Composer, Intent};
use crate::citation::{Citation, MAX_COMMENT, Source, collect};
use crate::i18n::{meaning, t};
use crate::pr_detail::render::{Kind, xs_button};
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon};
use crate::voice::field::{Field, Target};

const WIDTH: f32 = 320.;

/// Where the pencil of the quote that is commented on was last painted.
type Pencil = Rc<Cell<Option<Bounds<Pixels>>>>;

/// The spaces a quote brought with it, which leave with it.
#[derive(Clone, Copy)]
struct Spaces {
    before: bool,
    after: bool,
}

/// The comment that is being written.
struct Open {
    quote: Citation,
    /// Where the quote's link started when it was last looked for.
    at: usize,
    /// The passage a new quote was taken from, while it is on screen.
    source: Option<Source>,
    /// Set for a new quote: cancelling its comment takes it back.
    brought: Option<Spaces>,
    input: Entity<TextareaState>,
    speech: Field,
    /// "Discard your comment?" is asked.
    asks: bool,
    pencil: Pencil,
    popup: FocusHandle,
    keep: FocusHandle,
    _typed: Subscription,
}

impl Open {
    fn draft(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    fn is_changed(&self, cx: &App) -> bool {
        self.draft(cx).trim() != self.quote.comment.as_deref().unwrap_or_default().trim()
    }

    fn is_too_long(&self, cx: &App) -> bool {
        self.draft(cx).encode_utf16().count() > MAX_COMMENT
    }
}

#[derive(Default)]
pub(super) struct Comments {
    open: Option<Open>,
    /// The quote whose pencil has the keyboard, by the start of its link.
    focused: Option<usize>,
    focus: Option<FocusHandle>,
}

impl Composer {
    /// The quote whose comment is being written.
    pub fn commented(&self) -> Option<&Citation> {
        self.comments.open.as_ref().map(|open| &open.quote)
    }

    /// Whether text may go into the prompt now (`canInsertComposerText`).
    fn takes_text(&self, cx: &App) -> bool {
        if self.dictation_phase(cx).0.is_busy() {
            return false;
        }
        let Some((request, _)) = self.pending_question(cx) else {
            return true;
        };
        let takes_words = self
            .active_question(cx)
            .is_some_and(|(_, questions, index)| {
                questions[index].extra.get("allowCustomAnswer") != Some(&false.into())
            });
        takes_words && !self.session.read(cx).responding.contains(&request)
    }

    /// `citeAssistantText`: the quote goes in at the caret, and its comment is asked for.
    pub fn cite(
        &mut self,
        quote: &Citation,
        source: Source,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.takes_text(cx) {
            let toast = crate::toast::Toast::new(
                crate::toast::Kind::Warning,
                t("The composer is not ready"),
            );
            let says =
                t("Try citing the selection after the connection or pending input is resolved.");
            crate::toast::show(toast.description(says), cx);
            return false;
        }
        self.settle_comment(window, cx);
        let (text, caret) = {
            let input = self.input.read(cx);
            (input.value().to_string(), input.selected_range().start)
        };
        let glues = text[..caret].chars().next_back();
        let brought = Spaces {
            before: glues.is_some_and(|c| !c.is_whitespace()),
            after: !text[caret..].starts_with(' '),
        };
        let until = caret + usize::from(!brought.after);
        let at = caret + usize::from(brought.before);
        let space = if brought.before { " " } else { "" };
        self.put(
            caret..until,
            format!("{space}{} ", quote.markdown()),
            window,
            cx,
        );
        self.open_comment(at, Some(source), Some(brought), window, cx);
        true
    }

    fn put(
        &mut self,
        range: Range<usize>,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            input.set_selected_range(range, cx);
            input.replace(text, window, cx);
        });
        self.typed_answer(cx);
        self.sync_chips(cx);
        cx.notify();
    }

    fn open_comment(
        &mut self,
        at: usize,
        source: Option<Source>,
        brought: Option<Spaces>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let quotes = collect(&self.input.read(cx).value());
        let Some((_, quote)) = quotes.into_iter().find(|(range, _)| range.start == at) else {
            return;
        };
        let comment = quote.comment.clone().unwrap_or_default();
        let end = comment.len();
        let input = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx)
                .auto_grow(2, 7)
                .submit_on_enter(true)
                .default_value(comment);
            input.set_selected_range(end..end, cx);
            input
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let typed = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            InputEvent::Change => {
                if let Some(open) = &mut this.comments.open {
                    open.asks = false;
                }
                cx.notify();
            }
            InputEvent::PressEnter {
                secondary,
                shift: false,
            } => this.save_comment(*secondary, window, cx),
            _ => {}
        });
        self.comments.open = Some(Open {
            quote,
            at,
            source,
            brought,
            speech: Field::new(input.clone(), cx),
            input,
            asks: false,
            pencil: Pencil::default(),
            popup: cx.focus_handle(),
            keep: cx.focus_handle(),
            _typed: typed,
        });
        cx.notify();
    }

    /// Where the quote that is commented on is now: the nearest of its likes.
    fn commented_range(&self, cx: &App) -> Option<Range<usize>> {
        let open = self.comments.open.as_ref()?;
        let known = open.quote.markdown();
        let quotes = collect(&self.input.read(cx).value());
        quotes
            .into_iter()
            .filter(|(_, quote)| quote.markdown() == known)
            .map(|(range, _)| range)
            .min_by_key(|range| range.start.abs_diff(open.at))
    }

    /// Puts the comment into the quote; false when it cannot be taken as it is.
    fn write_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(open) = &self.comments.open else {
            return true;
        };
        if open.is_too_long(cx) || !self.takes_text(cx) {
            return false;
        }
        let next = open.quote.with_comment(&open.draft(cx));
        let Some(range) = self.commented_range(cx) else {
            return false;
        };
        if next == open.quote {
            return true;
        }
        self.put(range.clone(), next.markdown(), window, cx);
        if let Some(open) = &mut self.comments.open {
            (open.quote, open.at) = (next, range.start);
        }
        true
    }

    fn save_comment(&mut self, sends: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.comments.open else {
            return;
        };
        let waits = open
            .speech
            .submit_after(window, cx, move |this, window, cx| {
                this.save_comment(sends, window, cx);
            });
        if waits || !self.write_comment(window, cx) {
            return;
        }
        self.close_comment(true, window, cx);
        if sends {
            self.submit_as(Intent::Foreground, window, cx);
        }
    }

    /// Closes the comment; with `returns`, the caret goes behind the quote.
    fn close_comment(&mut self, returns: bool, window: &mut Window, cx: &mut Context<Self>) {
        let range = self.commented_range(cx);
        if self.comments.open.take().is_none() {
            return;
        }
        cx.notify();
        if !returns || self.dictation_phase(cx).0.is_busy() {
            return;
        }
        self.focus_behind(range, window, cx);
    }

    fn focus_behind(
        &mut self,
        range: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            if let Some(range) = range {
                // At the end of its line the space behind the quote comes first.
                let rest = &input.value()[range.end..];
                let ends = rest == " " || rest.starts_with(" \n");
                let caret = range.end + usize::from(ends);
                input.set_selected_range(caret..caret, cx);
            }
            input.focus(window, cx);
        });
    }

    /// Escape and Cancel: a comment that was changed is asked about first.
    fn cancel_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &mut self.comments.open else {
            return;
        };
        if open.is_changed(cx) {
            open.asks = true;
            window.focus(&open.keep, cx);
            cx.notify();
        } else {
            self.discard_comment(window, cx);
        }
    }

    fn discard_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let brought = self.comments.open.as_ref().and_then(|open| open.brought);
        let range = self.commented_range(cx);
        if let Some((brought, range)) = brought.zip(range) {
            let text = self.input.read(cx).value().to_string();
            let before = brought.before && text[..range.start].ends_with(' ');
            let after = brought.after && text[range.end..].starts_with(' ');
            let taken = range.start - usize::from(before)..range.end + usize::from(after);
            self.comments.open = None;
            self.put(taken, String::new(), window, cx);
            self.input.update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.close_comment(true, window, cx);
        }
    }

    fn keep_editing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.comments.open {
            open.asks = false;
            open.input.update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
        }
    }

    /// A press beside the comment keeps what was written.
    fn left_comment(&mut self, at: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.comments.open else {
            return;
        };
        let on_pencil = open.pencil.get();
        if on_pencil.is_some_and(|pencil| pencil.contains(&at.position)) {
            return;
        }
        self.finish_comment(window, cx);
    }

    fn finish_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.comments.open else {
            return;
        };
        let waits = open.speech.submit_after(window, cx, |this, window, cx| {
            this.finish_comment(window, cx);
        });
        if waits || open.is_changed(cx) && !self.write_comment(window, cx) {
            return;
        }
        let returns = self.comments.open.as_ref().is_some_and(|open| {
            open.popup.contains_focused(window, cx) || window.focused(cx).is_none()
        });
        self.close_comment(returns, window, cx);
    }

    /// Keeps the comment in the prompt that is about to leave the text box.
    pub(super) fn settle_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let range = self.commented_range(cx);
        let Some((open, range)) = self.comments.open.take().zip(range) else {
            return;
        };
        cx.notify();
        if !open.is_changed(cx) || open.is_too_long(cx) {
            return;
        }
        let next = open.quote.with_comment(&open.draft(cx)).markdown();
        self.input.update(cx, |input, cx| {
            input.set_selected_range(range, cx);
            input.replace(next, window, cx);
        });
    }

    /// Shows or puts away the comment of the quote at `at`.
    fn toggle_comment(&mut self, at: usize, window: &mut Window, cx: &mut Context<Self>) {
        let shown = self.commented_range(cx);
        if self.comments.open.is_some() {
            self.finish_comment(window, cx);
            if self.comments.open.is_some() || shown.is_some_and(|range| range.start == at) {
                return;
            }
        }
        if self.takes_text(cx) {
            self.open_comment(at, None, None, window, cx);
        }
    }

    /// The keys of the comment and of the pencils; true when one was for them.
    pub(super) fn comment_key(
        &mut self,
        keystroke: &gpui_kit::Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let modifiers = keystroke.modifiers;
        let bare = !modifiers.modified();
        if let Some(open) = &self.comments.open
            && open.popup.contains_focused(window, cx)
        {
            if keystroke.key != "escape" || !bare {
                return false;
            }
            if open.asks {
                self.keep_editing(window, cx);
            } else {
                self.cancel_comment(window, cx);
            }
            return true;
        }
        let on_pencil =
            (self.comments.focus.as_ref()).is_some_and(|focus| focus.is_focused(window));
        if on_pencil {
            let Some(at) = self.comments.focused else {
                return false;
            };
            match keystroke.key.as_str() {
                "enter" | "space" if bare => self.toggle_comment(at, window, cx),
                "tab" if bare => {
                    let quotes = collect(&self.input.read(cx).value());
                    let quote = quotes.into_iter().find(|(range, _)| range.start == at);
                    self.focus_behind(quote.map(|(range, _)| range), window, cx);
                }
                _ => return false,
            }
            self.comments.focused = None;
            return true;
        }
        let only_shift =
            modifiers.shift && !modifiers.control && !modifiers.alt && !modifiers.platform;
        if keystroke.key != "tab" || !only_shift || !self.is_focused(window, cx) {
            return false;
        }
        // The caret behind a quote, or behind the space that ends its line, leads to its pencil.
        let input = self.input.read(cx);
        let (text, caret) = (input.value(), input.selected_range());
        let ends = caret.end == text.len() || text[caret.end..].starts_with('\n');
        let after = if ends && text[..caret.end].ends_with(' ') {
            caret.end - 1
        } else {
            caret.end
        };
        let quotes = collect(&text);
        let Some((range, _)) =
            (quotes.into_iter()).find(|(range, _)| caret.is_empty() && range.end == after)
        else {
            return false;
        };
        let focus = self.comments.focus.get_or_insert_with(|| cx.focus_handle());
        window.focus(focus, cx);
        self.comments.focused = Some(range.start);
        cx.notify();
        true
    }

    /// Follows the quote, the passage it is from and the dictation. Called with every render.
    pub(super) fn follow_comment(&mut self, cx: &mut Context<Self>) {
        if self.comments.open.is_none() {
            return;
        }
        let Some(range) = self.commented_range(cx) else {
            self.comments.open = None;
            return;
        };
        let session = self.session.read(cx);
        let (server, project) = (session.current, session.current_project(cx));
        let view = session.thread.read(cx).list.viewport_bounds();
        let owner = self.attachment_key(cx).unwrap_or_default();
        let Some(open) = &mut self.comments.open else {
            return;
        };
        open.at = range.start;
        let line = open.source.as_ref().and_then(|source| source.line(cx));
        if !line.is_some_and(|line| line.bottom() > view.top() && line.top() < view.bottom()) {
            open.source = None;
        }
        let quote = open.quote.with_comment("").href();
        let target = Target {
            owner: format!("citation:{owner}:{quote}:{}", open.at).into(),
            server,
            project,
        };
        open.speech.follow(Some(target), cx);
    }

    /// What the quotes' chips need, for [`chip`].
    pub(super) fn quote_chips(&self, cx: &Context<Self>) -> Chips {
        let commented = self
            .commented_range(cx)
            .zip(self.comments.open.as_ref())
            .map(|(range, open)| (range.start, open.pencil.clone()));
        Chips {
            composer: cx.weak_entity(),
            commented,
            focused: self.comments.focused.zip(self.comments.focus.clone()),
        }
    }

    /// `AssistantCitationCommentEditor` in its popover.
    pub(super) fn comment_editor(&self, theme: &Theme, cx: &Context<Self>) -> Option<AnyElement> {
        let open = self.comments.open.as_ref()?;
        let line = open.source.as_ref().and_then(|source| source.line(cx));
        let (target, corner, anchor, gap) = match line {
            // The web's anchor is the box of the text, which ends 5px above its line's.
            Some(line) => (line, Anchor::BottomRight, Anchor::TopRight, -1.),
            None => {
                // Known from the frame after the chip was drawn.
                let pencil = open.pencil.get()?;
                (pencil, Anchor::TopRight, Anchor::BottomRight, -4.)
            }
        };
        let too_long = open.is_too_long(cx);
        let empty = open.input.read(cx).value().is_empty();
        let covered = open.speech.covers(cx);
        let field = div()
            .relative()
            .id("citation-comment-field")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if let Some(open) = &mut this.comments.open
                        && std::mem::take(&mut open.asks)
                    {
                        cx.notify();
                    }
                }),
            )
            .child(
                div()
                    .min_h(dp(64.))
                    .when(covered, |field| field.opacity(0.))
                    .child(
                        Textarea::new(&open.input)
                            .appearance(false)
                            // Its own padding is 4px at the sides, the web's `px-1`.
                            .xsmall()
                            .text_sm()
                            .line_height(dp(20.))
                            .py(dp(6.)),
                    ),
            )
            .when(empty && !covered, |field| {
                let hint = t("Add an optional comment...");
                let hint = crate::ui::textarea_hint(hint, 0., 0., theme);
                field.child(
                    hint.left(dp(4.))
                        .right(dp(4.))
                        .top(dp(6.))
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground),
                )
            });
        let field = open.speech.cover_empty(field, 4., cx);
        let field = open.speech.answers_shortcut(field, false);
        let actions = if open.asks {
            self.discard_actions(open, theme, cx)
        } else {
            self.comment_actions(open, too_long, theme, cx)
        };
        let row = div()
            .mt_2()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap_2()
            .when(open.asks, |row| {
                row.child(
                    div()
                        .mr_auto()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(t("Discard your comment?")),
                )
            })
            .children(open.speech.compact_level(cx))
            .children(open.speech.controls(false, theme, cx))
            .child(actions);
        let limit = too_long.then(|| {
            div()
                .pt_1()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.destructive)
                .child(tr!(
                    "Comments can contain up to {} characters.",
                    _ = crate::locale::number(MAX_COMMENT)
                ))
        });
        let popup = crate::ui::popup(theme)
            .id("citation-comment")
            .track_focus(&open.popup)
            .w(dp(WIDTH))
            .px_3()
            .py_2()
            .text_color(theme.foreground)
            .on_mouse_down_out(cx.listener(Self::left_comment))
            .child(field)
            .children(limit)
            .child(row);
        Some(
            deferred(
                anchored()
                    .attach(target, corner)
                    .anchor(anchor)
                    .offset(point(px(0.), dp(gap)))
                    .snap_to_window_with_margin(dp(5.))
                    .child(popup),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    fn discard_actions(&self, open: &Open, theme: &Theme, cx: &Context<Self>) -> gpui_kit::Div {
        div()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap_2()
            .child(
                xs_button(
                    "discard-comment",
                    None,
                    Some(t("Discard").into()),
                    Kind::DestructiveOutline,
                    theme,
                )
                .tab_index(0)
                .on_click(cx.listener(|this, _, window, cx| this.discard_comment(window, cx))),
            )
            .child(
                xs_button(
                    "keep-comment",
                    None,
                    Some(t("Keep editing").into()),
                    Kind::Primary,
                    theme,
                )
                .track_focus(&open.keep)
                .on_click(cx.listener(|this, _, window, cx| this.keep_editing(window, cx))),
            )
    }

    fn comment_actions(
        &self,
        open: &Open,
        too_long: bool,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> gpui_kit::Div {
        let send_keys = if cfg!(target_os = "macos") {
            "⌘↵"
        } else {
            "Ctrl+↵"
        };
        let phase = open.speech.phase(cx);
        let disabled = phase == crate::voice::Phase::Preparing || too_long && !phase.is_busy();
        let button = |id: &'static str, label: &'static str, kind| {
            // The comment keeps the keyboard.
            xs_button(id, None, Some(label.into()), kind, theme)
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        };
        let save = if too_long {
            button("save-comment", t("Shorten comment"), Kind::Primary)
        } else {
            let save = meaning(0x55ea_4384_a5be_a291, "Save");
            button("save-comment", save, Kind::Primary)
                .child(
                    div()
                        .text_color(theme.primary_foreground.opacity(0.7))
                        .child("↵"),
                )
                .tip(tr!("Save to composer ({shortcut})", shortcut = "↵"))
        };
        let act = |button: gpui_kit::Stateful<gpui_kit::Div>, sends: bool| {
            if disabled {
                return button.opacity(0.64).cursor_default();
            }
            button
                .tab_index(0)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.save_comment(sends, window, cx);
                }))
        };
        let cancel = button("cancel-comment", t("Cancel"), Kind::GhostMuted)
            .on_click(cx.listener(|this, _, window, cx| this.cancel_comment(window, cx)));
        let send = (!too_long).then(|| {
            let send = meaning(0x5b77_aa00_71e5_b735, "Send");
            let send = button("send-comment", send, Kind::Outline)
                .child(div().text_color(theme.muted_foreground).child(send_keys))
                .tip(tr!("Save and send ({shortcut})", shortcut = send_keys));
            act(send, true)
        });
        div()
            .flex()
            .items_center()
            .gap(dp(6.))
            .child(cancel)
            .child(act(save, false))
            .children(send)
    }
}

/// What the chips of the prompt's quotes need of the composer.
pub(super) struct Chips {
    composer: WeakEntity<Composer>,
    commented: Option<(usize, Pencil)>,
    focused: Option<(usize, FocusHandle)>,
}

/// A quote in the prompt, whose link starts at `at`: its text leads to the reply, its pencil to
/// the comment (`AssistantCitationChip`).
pub(super) fn chip(quote: &Citation, at: usize, chips: &Chips, theme: &Theme) -> AnyElement {
    let ink = crate::chips::citation_ink(theme);
    let target = quote.clone();
    let source = crate::chips::citation(&quote.label(), theme)
        .id(SharedString::from(format!("quote-{at}")))
        .cursor_pointer()
        .on_click(move |_, _, cx| crate::citation::show(&target, cx));
    let tip = if quote.comment.is_some() {
        t("Edit citation comment")
    } else {
        t("Add comment to citation")
    };
    let probe = (chips.commented.as_ref())
        .filter(|(commented, _)| *commented == at)
        .map(|(_, pencil)| {
            let pencil = pencil.clone();
            gpui_kit::canvas(
                move |bounds, window, _| {
                    if pencil.replace(Some(bounds)).is_none() {
                        // The popover hangs on it.
                        window.on_next_frame(|window, _| window.refresh());
                    }
                },
                |_, (), _, _| {},
            )
            .absolute()
            .size_full()
        });
    let focus = chips.focused.as_ref().filter(|(focused, _)| *focused == at);
    let composer = chips.composer.clone();
    let pencil = div()
        .id(SharedString::from(format!("quote-pencil-{at}")))
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(14.))
        .ml(dp(5.2))
        .rounded(dp(4.))
        .cursor_pointer()
        .hover(move |style| style.bg(ink.opacity(0.17)))
        .when_some(focus, |pencil, (_, focus)| {
            pencil
                .track_focus(focus)
                .border_1()
                .border_color(theme.ring)
        })
        .child(icon("pencil", dp(11.9), ink))
        .children(probe)
        .tip(tip)
        .on_click(move |_, window, cx| {
            let _ = composer.update(cx, |this, cx| this.toggle_comment(at, window, cx));
        });
    div()
        .flex()
        .max_w_full()
        .items_center()
        .child(source)
        .child(pencil)
        .into_any_element()
}
