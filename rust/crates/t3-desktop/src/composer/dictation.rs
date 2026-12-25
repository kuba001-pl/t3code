//! Dictation in the composer (`ChatComposer.tsx`, `useEnvironmentSpeechInput.ts`): the draft it
//! lends to [`crate::voice`], the frozen editor meanwhile, and a send that waits for the words.

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, IntoElement as _, ParentElement as _,
    SharedString, Styled as _, WeakEntity, Window, div,
};

use super::{Composer, Intent, attachments};
use crate::prefs::dp;
use crate::session::{Page, Selection};
use crate::theme::Theme;
use crate::voice::ui::{Meter, Mic};
use crate::voice::{self, Draft, Editor, Phase};

#[derive(Default)]
pub(super) struct Dictation {
    /// The draft or answer shown last, whose recording goes on without its text box.
    owner: Option<SharedString>,
    meter: Option<Entity<Meter>>,
}

/// The draft of `owner` as it is now, on screen or not.
fn read(composer: &WeakEntity<Composer>, owner: &str, cx: &mut App) -> Option<Draft> {
    let shown = composer.upgrade().and_then(|composer| {
        let composer = composer.read(cx);
        if composer.attachment_key(cx).as_deref() == Some(owner) {
            let input = composer.input.read(cx);
            return Some(Draft {
                text: input.value().to_string(),
                selection: input.selected_range(),
            });
        }
        composer.answer_of(owner).map(Draft::at_end)
    });
    shown.or_else(|| attachments::stored_text(owner, cx).map(Draft::at_end))
}

impl Composer {
    /// The answer to a question of the open card that another one covers.
    fn answer_of(&self, owner: &str) -> Option<String> {
        let request = self.question_request.as_ref()?;
        let question = owner.strip_prefix("question:")?.strip_prefix(request)?;
        let draft = self.drafts.get(question.strip_prefix(':')?);
        Some(draft.map(|draft| draft.custom.clone()).unwrap_or_default())
    }

    fn put_dictated(
        &mut self,
        owner: &str,
        text: String,
        caret: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.attachment_key(cx).as_deref() == Some(owner) {
            self.input.update(cx, |input, cx| {
                let all = input.value().len();
                input.set_selected_range(0..all, cx);
                input.replace(text, window, cx);
                input.set_selected_range(caret..caret, cx);
            });
            self.typed_answer(cx);
            self.sync_chips(cx);
            let covered = voice::handle(cx).is_some_and(|voice| voice.read(cx).is_covered(cx));
            if self.is_on_chat(cx) && !covered {
                self.focus(window, cx);
            }
        } else if self.answer_of(owner).is_some() {
            if let Some(question) = owner.rsplit(':').next() {
                self.drafts.entry(question.to_owned()).or_default().custom = text;
            }
        } else {
            attachments::store_text(owner, text, Some(self), cx);
        }
        cx.notify();
    }

    fn is_on_chat(&self, cx: &App) -> bool {
        self.session.read(cx).page == Page::Chat
    }

    fn dictated(&self, owner: SharedString, window: &Window, cx: &Context<Self>) -> Editor {
        let session = self.session.read(cx);
        let thread = session.surface_thread_id();
        let title = thread.as_ref().and_then(|id| session.shell.threads.get(id));
        let home = session.open_draft_home();
        let label = title.map(|thread| SharedString::from(thread.title.clone()));
        let (here, window) = (cx.weak_entity(), window.window_handle());
        let (shown, asked) = (here.clone(), owner.clone());
        let (written, reads) = (owner.clone(), here.clone());
        let reads_of = owner.clone();
        let opens = self.session.clone();
        let open = move |cx: &mut App| {
            opens.update(cx, |session, cx| match (&home, &thread) {
                (Some((id, home)), _) => session.open_draft(id.clone(), home.clone(), cx),
                (None, Some(id)) => session.select_thread(id.clone(), cx),
                (None, None) => {}
            });
        };
        Editor {
            owner,
            label,
            server: session.current,
            project: session.current_project(cx),
            persistent: true,
            offers_setup: true,
            inline_setup: true,
            cleanup: true,
            live_text: false,
            is_shown: Rc::new(move |cx| {
                shown.upgrade().is_some_and(|composer| {
                    let composer = composer.read(cx);
                    composer.is_on_chat(cx)
                        && composer.attachment_key(cx).as_deref() == Some(&*asked)
                })
            }),
            open: Some(Rc::new(open)),
            read: Rc::new(move |cx| read(&reads, &reads_of, cx)),
            write: Rc::new(move |text, caret, cx| {
                let left = text.clone();
                let done = window.update(cx, |_, window, cx| {
                    here.update(cx, |composer, cx| {
                        composer.put_dictated(&written, text, caret, window, cx);
                    })
                });
                // Its pane was closed meanwhile.
                if !matches!(done, Ok(Ok(()))) {
                    attachments::store_text(&written, left, None, cx);
                }
            }),
        }
    }

    /// The mic of the draft or answer on screen.
    pub(super) fn mic(&self, cx: &Context<Self>) -> Option<Mic> {
        let owner = SharedString::from(self.attachment_key(cx)?);
        let here = cx.weak_entity();
        let named = owner.clone();
        Some(Mic {
            owner,
            editor: Rc::new(move |window, cx| {
                let editor = here.update(cx, |composer, cx| {
                    composer.dictated(named.clone(), window, cx)
                });
                editor.ok()
            }),
            offers_setup: true,
            disabled: !self.takes_dictation(cx),
            compact: false,
        })
    }

    /// `dictationDisabled`, the other way round.
    fn takes_dictation(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        let answers = self
            .active_question(cx)
            .is_none_or(|(request, questions, index)| {
                let own = questions[index].extra.get("allowCustomAnswer");
                own.and_then(serde_json::Value::as_bool) != Some(false)
                    && !session.responding.contains(&request)
            });
        answers
            && session.is_connected()
            && !session.grants.deny("orchestration:operate")
            && !self.pending_approval(cx)
    }

    /// How far the dictation into the text on screen is, and whether that text was empty.
    pub(super) fn dictation_phase(&self, cx: &App) -> (Phase, bool) {
        let owner = self.attachment_key(cx);
        let Some((voice, owner)) = voice::handle(cx).zip(owner) else {
            return (Phase::Idle, false);
        };
        let seen = voice.read(cx).view(&owner, true);
        (seen.phase, !seen.had_text)
    }

    /// Whether another question of the same card is still being dictated to.
    pub(super) fn answers_elsewhere(&self, request: &str, cx: &App) -> bool {
        let own = self.attachment_key(cx);
        voice::handle(cx).is_some_and(|voice| {
            let voice = voice.read(cx);
            voice.current().is_some_and(|(editor, phase, _)| {
                let rest = editor.owner.strip_prefix("question:");
                phase.is_busy()
                    && own.as_deref() != Some(&*editor.owner)
                    && rest.is_some_and(|rest| rest.starts_with(request))
            })
        })
    }

    /// Holds the text still while words are on their way into it, and tells the recording when
    /// its text box shows something else.
    pub(super) fn follow_dictation(&mut self, cx: &mut Context<Self>) {
        let owner = self.attachment_key(cx).map(SharedString::from);
        if owner != self.dictation.owner {
            let left = std::mem::replace(&mut self.dictation.owner, owner);
            if let Some((voice, left)) = voice::handle(cx).zip(left) {
                cx.defer(move |cx| voice.update(cx, |voice, cx| voice.leave(&left, cx)));
            }
        }
        let (phase, _) = self.dictation_phase(cx);
        let frozen = phase.is_busy();
        self.input
            .update(cx, |input, cx| input.set_readonly(frozen, cx));
        let meters = matches!(
            phase,
            Phase::Recording | Phase::Transcribing | Phase::PostProcessing
        );
        if !meters {
            self.dictation.meter = None;
        } else if self.dictation.meter.is_none()
            && let Some(voice) = voice::handle(cx)
        {
            let meter = cx.new(|cx| Meter::new(&voice, true, cx));
            self.dictation.meter = Some(meter);
        }
    }

    /// Sends once what is being said is in the text. False when nothing is being said.
    pub(super) fn submit_after_dictation(
        &mut self,
        intent: Intent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (phase, _) = self.dictation_phase(cx);
        if !phase.is_busy() {
            return false;
        }
        let Some((voice, owner)) = voice::handle(cx).zip(self.attachment_key(cx)) else {
            return false;
        };
        // "Preparing voice input" blocks the send.
        if phase == Phase::Preparing {
            return true;
        }
        let (here, window) = (cx.weak_entity(), window.window_handle());
        let asked = owner.clone();
        let submit = Box::new(move |_: String, cx: &mut App| {
            let _ = window.update(cx, |_, window, cx| {
                here.update(cx, |composer, cx| {
                    if composer.attachment_key(cx).as_ref() == Some(&asked) {
                        composer.submit_as(intent, window, cx);
                    }
                })
            });
        });
        cx.defer(move |cx| {
            voice.update(cx, |voice, cx| voice.submit_after(&owner, submit, cx));
        });
        true
    }

    /// The level bars in the place of an empty draft.
    pub(super) fn dictation_row(&self, cx: &App) -> Option<AnyElement> {
        let (phase, empty) = self.dictation_phase(cx);
        let meter = self.dictation.meter.as_ref().filter(|_| empty)?;
        Some(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(dp(-4.))
                .right(dp(-4.))
                .flex()
                .items_center()
                .child(voice::ui::level_row(meter, phase))
                .into_any_element(),
        )
    }

    /// The meter above the composer while its draft had text already.
    pub(super) fn dictation_pill(&self, theme: &Theme, cx: &App) -> Option<AnyElement> {
        let (phase, empty) = self.dictation_phase(cx);
        let shows = !empty && matches!(phase, Phase::Recording | Phase::Transcribing);
        let meter = self.dictation.meter.as_ref().filter(|_| shows)?;
        let thread = self.session.read(cx).thread.read(cx);
        let raised = matches!(self.session.read(cx).selection, Selection::Thread(_))
            && crate::minimap::is_away(&thread.list);
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_full()
                .map(|place| {
                    if raised {
                        place.mb(dp(48.))
                    } else {
                        place.mb_2()
                    }
                })
                .flex()
                .justify_center()
                .child(voice::ui::level_pill(meter, phase, theme))
                .into_any_element(),
        )
    }

    /// The mic and what it has to say, for the footer row it stands in.
    pub(super) fn dictation_controls(
        &self,
        top: f32,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> (Option<AnyElement>, Option<AnyElement>) {
        let Some(mic) = self.mic(cx).filter(|mic| mic.shows(cx)) else {
            return (None, None);
        };
        let notice = mic.notice(theme, cx).map(|notice| {
            let place = div().absolute().top(dp(top)).left_2().right_2();
            place.child(notice).into_any_element()
        });
        (mic.button(theme, cx), notice)
    }

    /// The shortcut; false when the mic would not take it either.
    pub fn dictate(this: &Entity<Self>, window: &mut Window, cx: &mut App) -> bool {
        let mic = this.update(cx, |composer, cx| composer.mic(cx));
        mic.is_some_and(|mic| mic.chord(window, cx))
    }
}

/// The composer's own key context, whose mic takes the shortcut while it has the focus.
pub(super) fn answers_shortcut<E: gpui_kit::InteractiveElement>(
    root: E,
    cx: &Context<Composer>,
) -> E {
    let here = cx.weak_entity();
    root.on_action(move |_: &voice::Dictate, window, cx| {
        let taken = here
            .upgrade()
            .is_some_and(|composer| Composer::dictate(&composer, window, cx));
        if !taken {
            cx.propagate();
        }
    })
}
