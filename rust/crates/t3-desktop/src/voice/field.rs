//! Dictation into a plain text field (`useTextFieldSpeech.tsx`): comments and reviews.

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::component::input::TextareaState;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement, IntoElement as _,
    ParentElement, SharedString, Styled as _, Subscription, Window, deferred, div,
};
use t3_client::t3_protocol::common::ProjectId;
use t3_client::t3_protocol::shell::ServerKey;

use super::ui::{Meter, Mic, level_pill, level_row};
use super::{Draft, Editor, Phase, handle};
use crate::prefs::dp;
use crate::theme::Theme;

/// Whose words the field takes, and where they are spelled and cleaned up.
#[derive(Clone)]
pub struct Target {
    pub owner: SharedString,
    pub server: ServerKey,
    pub project: Option<ProjectId>,
}

pub struct Field {
    input: Entity<TextareaState>,
    target: Option<Target>,
    meter: Option<Entity<Meter>>,
    /// Whose words are dropped when the view goes.
    owner: Rc<RefCell<Option<SharedString>>>,
    _follow: Vec<Subscription>,
}

fn leave(owner: SharedString, cx: &mut App) {
    if let Some(voice) = handle(cx) {
        voice.update(cx, |voice, cx| voice.leave(&owner, cx));
    }
}

impl Field {
    /// `view` draws the field, and again when the dictation goes on.
    pub fn new<V: 'static>(input: Entity<TextareaState>, cx: &mut Context<V>) -> Self {
        let owner = Rc::<RefCell<Option<SharedString>>>::default();
        let mut follow: Vec<_> = (handle(cx).iter())
            .map(|voice| cx.observe(voice, |_, _, cx| cx.notify()))
            .collect();
        let left = owner.clone();
        follow.push(cx.on_release(move |_, cx| {
            if let Some(owner) = left.take() {
                leave(owner, cx);
            }
        }));
        Self {
            input,
            target: None,
            meter: None,
            owner,
            _follow: follow,
        }
    }

    /// Holds the text still while words are on their way into it. What was said into a field that
    /// is gone, or now shows another draft, is dropped. Called with every render.
    pub fn follow(&mut self, target: Option<Target>, cx: &mut App) {
        let owner = target.as_ref().map(|target| target.owner.clone());
        let left = self.owner.replace(owner.clone());
        self.target = target;
        if let Some(left) = left.filter(|left| Some(left) != owner.as_ref()) {
            cx.defer(move |cx| leave(left, cx));
        }
        let Some(voice) = handle(cx) else {
            return;
        };
        let phase = self.phase(cx);
        let frozen = phase.is_busy();
        self.input
            .update(cx, |input, cx| input.set_readonly(frozen, cx));
        if !frozen || phase == Phase::Preparing {
            self.meter = None;
        } else if self.meter.is_none() {
            self.meter = Some(cx.new(|cx| Meter::new(&voice, true, cx)));
        }
    }

    pub fn phase(&self, cx: &App) -> Phase {
        let seen = self.target.as_ref().zip(handle(cx));
        seen.map_or(Phase::Idle, |(target, voice)| {
            voice.read(cx).view(&target.owner, false).phase
        })
    }

    /// Whether the field may be sent as it is: with text, or with words on their way.
    pub fn sends(&self, cx: &App) -> bool {
        match self.phase(cx) {
            Phase::Preparing => false,
            phase => phase.is_busy() || !self.input.read(cx).value().trim().is_empty(),
        }
    }

    fn mic(&self, disabled: bool) -> Option<Mic> {
        let target = self.target.clone()?;
        let input = self.input.downgrade();
        Some(Mic {
            owner: target.owner.clone(),
            editor: Rc::new(move |window, _| {
                let (read, write, window) = (input.clone(), input.clone(), window.window_handle());
                Some(Editor {
                    owner: target.owner.clone(),
                    label: None,
                    server: target.server,
                    project: target.project.clone(),
                    persistent: false,
                    offers_setup: false,
                    inline_setup: false,
                    cleanup: true,
                    live_text: false,
                    is_shown: Rc::new(|_| true),
                    open: None,
                    read: Rc::new(move |cx| {
                        let input = read.upgrade()?;
                        let input = input.read(cx);
                        Some(Draft {
                            text: input.value().to_string(),
                            selection: input.selected_range(),
                        })
                    }),
                    write: Rc::new(move |text, caret, cx| {
                        let _ = window.update(cx, |_, window, cx| {
                            write.update(cx, |input, cx| {
                                let all = input.value().len();
                                input.set_selected_range(0..all, cx);
                                input.replace(text, window, cx);
                                input.set_selected_range(caret..caret, cx);
                                input.focus(window, cx);
                            })
                        });
                    }),
                })
            }),
            offers_setup: false,
            disabled,
            compact: true,
        })
    }

    /// `TextFieldSpeechControls`, for the row under the field.
    pub fn controls(&self, disabled: bool, theme: &Theme, cx: &App) -> Option<AnyElement> {
        self.mic(disabled)?.controls(theme, cx)
    }

    /// Whether the level stands where the field's hint does.
    pub fn covers(&self, cx: &App) -> bool {
        let seen = self.target.as_ref().zip(handle(cx));
        seen.is_some_and(|(target, voice)| {
            let voice = voice.read(cx);
            voice.view(&target.owner, false).covers_draft()
        })
    }

    /// The meter, and whether it stands in for the empty field or beside its text.
    fn level(&self, cx: &App) -> Option<(&Entity<Meter>, Phase, bool, bool)> {
        let voice = handle(cx)?;
        let seen = voice.read(cx).view(&self.target.as_ref()?.owner, false);
        Some((
            self.meter.as_ref()?,
            seen.phase,
            seen.covers_draft(),
            seen.level_floats(),
        ))
    }

    /// The level beside the controls, while the field has text.
    pub fn compact_level(&self, cx: &App) -> Option<AnyElement> {
        let (meter, phase, _, floats) = self.level(cx)?;
        let line = level_row(meter, phase).h(dp(20.)).min_w(dp(24.)).flex_1();
        floats.then(|| line.into_any_element())
    }

    /// The level in the place of an empty field.
    pub fn cover_empty<E: ParentElement>(&self, field: E, pad: f32, cx: &App) -> E {
        let Some((meter, phase, covers, _)) = self.level(cx) else {
            return field;
        };
        let level = covers.then(|| {
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .px(dp(pad))
                .child(level_row(meter, phase))
        });
        field.children(level)
    }

    /// `TextFieldDictationCover`: the level in the place of an empty field, or over one that has
    /// text.
    pub fn cover<E: ParentElement>(&self, field: E, pad: f32, theme: &Theme, cx: &App) -> E {
        let field = self.cover_empty(field, pad, cx);
        let Some((meter, phase, _, true)) = self.level(cx) else {
            return field;
        };
        let pill = div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_full()
            .mb_1()
            .flex()
            .justify_center()
            .child(level_pill(meter, phase, theme));
        field.child(deferred(pill).with_priority(2))
    }

    /// Lets the shortcut dictate into this field while it has the focus.
    pub fn answers_shortcut<E: InteractiveElement>(&self, root: E, disabled: bool) -> E {
        let mic = self.mic(disabled);
        root.on_action(move |_: &super::Dictate, window, cx| {
            if !mic.as_ref().is_some_and(|mic| mic.chord(window, cx)) {
                cx.propagate();
            }
        })
    }

    /// Has `submit` run once what is being said is in the field. False when nothing is.
    pub fn submit_after<V: 'static>(
        &self,
        window: &Window,
        cx: &mut Context<V>,
        submit: impl FnOnce(&mut V, &mut Window, &mut Context<V>) + 'static,
    ) -> bool {
        let phase = self.phase(cx);
        let (true, Some(voice), Some(target)) = (phase.is_busy(), handle(cx), &self.target) else {
            return false;
        };
        if phase == Phase::Preparing {
            return true;
        }
        let (here, window, owner) = (cx.weak_entity(), window.window_handle(), &target.owner);
        let submit = Box::new(move |_: String, cx: &mut App| {
            let _ = window.update(cx, |_, window, cx| {
                here.update(cx, |this, cx| submit(this, window, cx))
            });
        });
        voice.update(cx, |voice, cx| voice.submit_after(owner, submit, cx))
    }
}
