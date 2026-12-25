//! What every editor shows of dictation (`ComposerSpeechButton.tsx`, `VoiceInputErrorPill.tsx`,
//! `VoiceLevelLine.tsx`, `VoiceInputPill.tsx`), and the pill that names a draft off screen
//! (`GlobalVoiceInputIndicator.tsx`).

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _,
    IntoElement as _, MouseButton, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};

use super::{Code, Editor, Failure, Levels, Phase, Recovery, Voice, handle, text};
use crate::i18n::{meaning, t};
use crate::prefs::dp;
use crate::session::{OpenSettings, SessionHandle};
use crate::settings::widgets::fade;
use crate::theme::{Theme, radius};
use crate::ui::{Tipped as _, icon, spinner, theme};

const BAR: f32 = 2.;
const PITCH: f32 = 5.;

/// A row of thin bars that scrolls the microphone's level. It draws when a level arrives.
pub struct Meter {
    levels: Entity<Levels>,
    fades: bool,
    _follow: Subscription,
}

impl Meter {
    pub fn new(voice: &Entity<Voice>, fades: bool, cx: &mut Context<Self>) -> Self {
        let levels = voice.read(cx).levels.clone();
        Self {
            _follow: cx.observe(&levels, |_, _, cx| cx.notify()),
            levels,
            fades,
        }
    }
}

/// Ordinary speech sits low on the meter's scale.
fn lift(level: f32) -> f32 {
    (level.max(0.) * 2.5).min(1.).powf(0.75)
}

/// The bars of `history`, newest last: each one's share of the height, and its opacity.
fn bars(
    history: &std::collections::VecDeque<f32>,
    count: usize,
    fades: bool,
    still: bool,
) -> Vec<(f32, f32)> {
    let current = lift(history.back().copied().unwrap_or(0.));
    let bar = |index: usize| {
        let at = (history.len() + index).checked_sub(count);
        let level = at.and_then(|at| history.get(at)).copied().unwrap_or(0.);
        let level = if still { 0.4 } else { lift(level) };
        let place = if count > 1 {
            index as f32 / (count - 1) as f32
        } else {
            1.
        };
        let edge = if fades {
            (place / 0.28).min((1. - place) / 0.06).min(1.)
        } else {
            1.
        };
        let voice = if still {
            0.3 + current * 0.6
        } else {
            0.4 + level * 0.6
        };
        (level, voice * edge)
    };
    (0..count).map(bar).collect()
}

impl Render for Meter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui_kit::IntoElement {
        let (levels, fades) = (self.levels.clone(), self.fades);
        let ink = theme(cx).foreground;
        gpui_kit::canvas(
            |_, _, _| {},
            move |bounds, (), window, cx| {
                let (bar, pitch) = (dp(BAR), dp(PITCH));
                let count = ((bounds.size.width + pitch - bar) / pitch).floor().max(1.) as usize;
                let still = cx.reduce_motion();
                let history = &levels.read(cx).history;
                for (index, (level, alpha)) in
                    bars(history, count, fades, still).into_iter().enumerate()
                {
                    let height = (bounds.size.height * level).max(bar);
                    let left = bounds.left() + pitch * index as f32;
                    let top = bounds.top() + (bounds.size.height - height) / 2.;
                    let place = gpui_kit::Bounds::new(
                        gpui_kit::point(left, top),
                        gpui_kit::size(bar, height),
                    );
                    let quad = gpui_kit::fill(place, ink.opacity(alpha));
                    window.paint_quad(quad.corner_radii(bar / 2.));
                }
            },
        )
        .size_full()
    }
}

/// `VoiceInputPill`: the capsule every state renders in.
fn capsule(compact: bool, failed: bool, theme: &Theme) -> Div {
    let (fill, ring) = if failed {
        (
            theme.destructive.opacity(0.06),
            theme.destructive.opacity(0.24),
        )
    } else {
        (fade(theme.muted, 0.48), theme.border)
    };
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap(dp(6.))
        .h(dp(if compact { 24. } else { 32. }))
        .p(dp(2.) - px(1.))
        .rounded_full()
        .border_1()
        .border_color(ring)
        .bg(fill)
        .when(failed, |pill| pill.text_color(theme.destructive))
}

/// Backs a translucent capsule that floats over other content.
fn floating(pill: impl gpui_kit::IntoElement, theme: &Theme) -> Div {
    div()
        .rounded_full()
        .bg(theme.popover)
        .shadow(vec![
            crate::ui::css_shadow(gpui_kit::black().opacity(0.1), 10., 15., -3.),
            crate::ui::css_shadow(gpui_kit::black().opacity(0.1), 4., 6., -4.),
        ])
        .child(pill)
}

/// A `ghost` button that leaves the focus where it is.
fn ghost(id: impl Into<SharedString>, height: f32, theme: &Theme) -> Stateful<Div> {
    let hover = theme.accent;
    div()
        .id(id.into())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(dp(height))
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
}

/// `icon-sm-pill` and `icon-xs-pill`.
fn round(id: impl Into<SharedString>, glyph: &str, compact: bool, theme: &Theme) -> Stateful<Div> {
    let (size, mark) = if compact { (20., 14.) } else { (28., 16.) };
    ghost(id, size, theme)
        .w(dp(size))
        .rounded_full()
        .child(icon(glyph, dp(mark), theme.muted_foreground))
}

/// `sm-pill` and `xs-pill`.
fn worded(
    id: impl Into<SharedString>,
    label: &'static str,
    compact: bool,
    theme: &Theme,
) -> Stateful<Div> {
    ghost(id, if compact { 20. } else { 28. }, theme)
        .rounded_full()
        .when_else(
            compact,
            |button| button.px(dp(8.)).text_xs().line_height(dp(16.)),
            |button| button.px(dp(11.)),
        )
        .child(label)
}

/// The recording-stop square.
fn stop_glyph(theme: &Theme) -> Div {
    let square = div().size(dp(8.)).rounded(dp(1.5)).bg(theme.destructive);
    div()
        .flex()
        .flex_none()
        .size(dp(12.))
        .items_center()
        .justify_center()
        .child(square)
}

fn skip_label() -> &'static str {
    meaning(0x6d11_65b9_3174_6846, "Skip")
}

/// `resolveSpeechPresentation`: the line of a phase that is neither idle nor failed.
fn status(phase: Phase, download: Option<(f64, f64)>) -> SharedString {
    match phase {
        _ if download.is_some() => {
            let (done, size) = download.unwrap_or_default();
            let percent = text::download_percent(done, size.max(1.));
            crate::tr!("Downloading model {percent}%", percent).into()
        }
        Phase::Preparing => t("Starting…").into(),
        Phase::Transcribing => t("Transcribing…").into(),
        Phase::PostProcessing => t("Cleaning up…").into(),
        Phase::Idle | Phase::Error | Phase::Recording => SharedString::default(),
    }
}

/// `VOICE_ERROR_LABELS`.
fn short(failure: &Failure) -> &'static str {
    match failure.code {
        Some(Code::MicrophoneBlocked) => t("Mic blocked"),
        Some(Code::MicrophoneMissing) => t("No mic found"),
        Some(Code::DraftUnavailable) => t("Draft unavailable"),
        Some(Code::Unavailable) => t("Voice input unavailable"),
        Some(Code::StartFailed) => t("Couldn’t start"),
        Some(Code::FinishFailed) => t("Couldn’t finish"),
        Some(Code::TranscriptionFailed) => t("Transcription failed"),
        Some(Code::DraftChanged) => t("Draft changed"),
        Some(Code::NoSpeech) => t("No speech heard"),
        Some(Code::MicrophoneFailed) => t("Mic failed"),
        Some(Code::MicrophoneDisconnected) => t("Mic disconnected"),
        None => t("Voice input failed"),
    }
}

type Act = Rc<dyn Fn(&mut Window, &mut App)>;

/// `VoiceInputErrorPill`.
fn failed_pill(
    owner: &SharedString,
    failure: &Failure,
    compact: bool,
    disabled: bool,
    escapes: bool,
    retry: Act,
    theme: &Theme,
) -> AnyElement {
    let dismiss = {
        let owner = owner.clone();
        move |cx: &mut App| {
            if let Some(voice) = handle(cx) {
                voice.update(cx, |voice, cx| voice.cancel(&owner, cx));
            }
        }
    };
    let close = dismiss.clone();
    let action = failure.recovery.map(|recovery| {
        let label = match (recovery, failure.code) {
            (Recovery::Settings, _) => t("Settings"),
            (_, Some(Code::TranscriptionFailed)) => meaning(0xf910_6424_bd11_8ead, "Retry"),
            _ => t("Record again"),
        };
        let hover = if theme.is_dark() {
            theme.input.opacity(0.64)
        } else {
            theme.accent.opacity(0.5)
        };
        worded("voice-error-action", label, compact, theme)
            .border_1()
            .border_color(theme.input)
            .bg(crate::settings::widgets::outline_bg(theme))
            .hover(move |style| style.bg(hover))
            .when(disabled, |button| button.opacity(0.64).cursor_default())
            .when(!disabled, |button| {
                button.on_click(move |_, window, cx| {
                    if recovery == Recovery::Settings {
                        dismiss(cx);
                        open_settings("/settings/voice", cx);
                    } else {
                        retry(window, cx);
                    }
                })
            })
    });
    let has_action = action.is_some();
    capsule(compact, true, theme)
        .child(
            round("voice-error-dismiss", "x", compact, theme)
                .tip(if escapes {
                    crate::i18n::once(crate::tr!("Dismiss ({shortcut})", shortcut = "Esc"))
                } else {
                    t("Dismiss")
                })
                .on_click(move |_, _, cx| close(cx)),
        )
        .child(
            div()
                .id("voice-error")
                .flex()
                .min_w_0()
                .items_center()
                .gap(dp(6.))
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .tip(failure.message.clone())
                .child(icon("circle-alert", dp(14.), theme.destructive).flex_none())
                .child(div().min_w_0().truncate().child(short(failure))),
        )
        .children(action)
        .when(!has_action, |pill| pill.child(div().flex_none().w(dp(6.))))
        .into_any_element()
}

pub fn open_settings(page: &'static str, cx: &mut App) {
    let session = cx.global::<SessionHandle>().0.clone();
    session.update(cx, |_, cx| cx.emit(OpenSettings(page)));
}

/// One text box's dictation.
#[derive(Clone)]
pub struct Mic {
    pub owner: SharedString,
    /// The draft as it is when the mic is pressed.
    pub editor: Rc<dyn Fn(&mut Window, &mut App) -> Option<Editor>>,
    pub offers_setup: bool,
    pub disabled: bool,
    /// The `xs` controls beside a text field.
    pub compact: bool,
}

impl Mic {
    /// The mic was pressed, or its shortcut.
    pub fn press(&self, window: &mut Window, cx: &mut App) {
        let Some(voice) = handle(cx) else {
            return;
        };
        let seen = voice.read(cx).view(&self.owner, self.offers_setup);
        if seen.phase == Phase::Recording {
            voice.update(cx, |voice, cx| voice.stop(cx));
        } else if self.starts(&voice, cx)
            && let Some(editor) = (self.editor)(window, cx)
        {
            voice.update(cx, |voice, cx| voice.start(editor, cx));
        }
    }

    fn starts(&self, voice: &Entity<Voice>, cx: &App) -> bool {
        let seen = voice.read(cx).view(&self.owner, self.offers_setup);
        !self.disabled && seen.available && !seen.phase.is_busy()
    }

    /// The shortcut went down over this text box; false when it is not for it.
    pub fn chord(&self, window: &mut Window, cx: &mut App) -> bool {
        let Some(voice) = handle(cx) else {
            return false;
        };
        if voice.read(cx).is_busy() {
            voice.update(cx, |voice, cx| voice.chord(None, cx));
            return true;
        }
        if !self.starts(&voice, cx) {
            return false;
        }
        let editor = (self.editor)(window, cx);
        voice.update(cx, |voice, cx| voice.chord(editor, cx));
        true
    }

    fn act(&self) -> Act {
        let mic = self.clone();
        Rc::new(move |window, cx| mic.press(window, cx))
    }

    /// Whether the mic stands in the row. Another draft's recording dims it in place.
    pub fn shows(&self, cx: &App) -> bool {
        handle(cx).is_some_and(|voice| {
            let seen = voice.read(cx).view(&self.owner, self.offers_setup);
            seen.available
                || seen.phase != Phase::Idle
                || !self.compact && (seen.busy_elsewhere || seen.download.is_some())
        })
    }

    /// The one control: a mic that becomes Stop while it records and a spinner while dictation
    /// starts or the transcript is on its way.
    pub fn button(&self, theme: &Theme, cx: &App) -> Option<AnyElement> {
        let voice = handle(cx).filter(|_| self.shows(cx))?;
        let seen = voice.read(cx).view(&self.owner, self.offers_setup);
        let download = seen.download.filter(|_| seen.phase == Phase::Idle);
        let recording = seen.phase == Phase::Recording;
        let idle = !seen.phase.is_busy() && download.is_none();
        let retries = (seen.failure).is_some_and(|f| f.code == Some(Code::TranscriptionFailed));
        let mut label: SharedString = match () {
            () if idle && retries => t("Retry transcription").into(),
            () if idle => t("Start voice input").into(),
            () if recording => t("Stop voice input").into(),
            () => status(seen.phase, download),
        };
        if let Some(spec) = shortcut(cx).filter(|_| idle || recording) {
            label = format!("{label} ({})", crate::keybindings::label(&spec)).into();
        }
        if recording {
            label = format!("{label}\n{}", t("Esc discards the recording")).into();
        }
        let (size, mark) = if self.compact { (24., 14.) } else { (28., 16.) };
        let blocked = idle && (self.disabled || seen.busy_elsewhere);
        let press = self.act();
        let hover = theme.accent;
        let button = div()
            .id("voice")
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(size))
            .rounded(radius())
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .child(if idle {
                icon("mic", dp(mark), theme.muted_foreground).into_any_element()
            } else if recording {
                stop_glyph(theme).into_any_element()
            } else {
                spinner("voice-spinner", 14., theme.muted_foreground, cx)
            });
        Some(if blocked {
            button.opacity(0.64).into_any_element()
        } else {
            button
                .hover(move |style| style.bg(hover))
                .tip(label)
                .when(idle || recording, |button| {
                    button
                        .cursor_pointer()
                        .on_click(move |_, window, cx| press(window, cx))
                })
                .when(idle, |button| {
                    button.on_hover(move |over, _, cx| {
                        if *over {
                            voice.update(cx, |voice, cx| voice.prewarm(cx));
                        }
                    })
                })
                .into_any_element()
        })
    }

    /// Beside a text field: the mic, its error in its place, and Skip while the transcript is
    /// cleaned up (`ComposerSpeechControls`).
    pub fn controls(&self, theme: &Theme, cx: &App) -> Option<AnyElement> {
        let voice = handle(cx).filter(|_| self.shows(cx))?;
        let seen = voice.read(cx).view(&self.owner, self.offers_setup);
        if let Some(failure) = seen.failure {
            let retry = self.act();
            let pill = failed_pill(
                &self.owner,
                failure,
                true,
                self.disabled,
                true,
                retry,
                theme,
            );
            return Some(pill);
        }
        let skip = (seen.phase == Phase::PostProcessing).then(|| skip(true, theme));
        let row = div().flex().flex_none().items_center().gap(dp(8.));
        let row = row.children(skip).children(self.button(theme, cx));
        Some(row.into_any_element())
    }

    /// What dictation has to say while the mic stays put (`ComposerSpeechNotice`), for a parent
    /// that is as wide as the row and stands where the row does.
    pub fn notice(&self, theme: &Theme, cx: &App) -> Option<AnyElement> {
        let voice = handle(cx)?;
        let seen = voice.read(cx).view(&self.owner, self.offers_setup);
        let muted = theme.muted_foreground;
        let line = |status: SharedString| {
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .text_sm()
                .line_height(dp(20.))
                .text_color(muted)
                .child(spinner("voice-notice-spinner", 14., muted, cx))
                .child(div().min_w_0().truncate().child(status))
        };
        let pill = match (seen.phase, seen.failure, seen.download) {
            (Phase::Idle, _, Some(download)) => {
                let cancel = voice.clone();
                capsule(false, false, theme)
                    .child(
                        round("voice-download-cancel", "x", false, theme)
                            .tip(t("Cancel download"))
                            .on_click(move |_, _, cx| {
                                cancel.update(cx, |voice, cx| voice.cancel_download(cx));
                            }),
                    )
                    .child(line(status(Phase::Preparing, Some(download))).pr(dp(10.)))
                    .into_any_element()
            }
            (Phase::Error, Some(failure), _) if failure.code == Some(Code::NoSpeech) => {
                capsule(false, false, theme)
                    .child(heard_nothing(theme))
                    .into_any_element()
            }
            (Phase::Error, Some(failure), _) => {
                let retry = self.act();
                failed_pill(
                    &self.owner,
                    failure,
                    false,
                    self.disabled,
                    true,
                    retry,
                    theme,
                )
            }
            (Phase::PostProcessing, ..) => capsule(false, false, theme)
                .child(line(status(Phase::PostProcessing, None)).pl(dp(12.)))
                .child(skip(false, theme))
                .into_any_element(),
            _ => return None,
        };
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_full()
                .mb_2()
                .flex()
                .justify_end()
                .child(floating(pill, theme).min_w_0().max_w(dp(352.)).occlude())
                .into_any_element(),
        )
    }
}

fn heard_nothing(theme: &Theme) -> Div {
    div()
        .px(dp(12.))
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.muted_foreground)
        .child(t("No speech heard"))
}

fn skip(compact: bool, theme: &Theme) -> Stateful<Div> {
    worded("voice-skip", skip_label(), compact, theme).on_click(|_, _, cx| {
        if let Some(voice) = handle(cx) {
            voice.update(cx, |voice, _| voice.skip_cleanup());
        }
    })
}

pub fn shortcut(cx: &App) -> Option<String> {
    crate::keybindings::shortcut("composer.dictation", "mod+shift+d", cx)
}

/// The level in the place of an empty draft's text; after Stop it holds its last shape, dimmed.
pub fn level_row(meter: &Entity<Meter>, phase: Phase) -> Div {
    div()
        .h(dp(32.))
        .w_full()
        .when(phase != Phase::Recording, |row| row.opacity(0.5))
        .child(meter.clone())
}

/// The meter that floats above a draft which already had text (`ComposerDictationLevelPill`).
pub fn level_pill(meter: &Entity<Meter>, phase: Phase, theme: &Theme) -> Div {
    let line = level_row(meter, phase).h(dp(20.)).w(dp(160.)).flex_none();
    let row = div().flex().items_center().px(dp(12.)).child(line);
    floating(capsule(false, false, theme).child(row), theme)
}

/// Names the draft that records while it is off screen, so it can be stopped or returned to.
pub struct Indicator {
    voice: Entity<Voice>,
    meter: Option<Entity<Meter>>,
    _follow: Subscription,
}

impl Indicator {
    pub fn new(voice: Entity<Voice>, cx: &mut Context<Self>) -> Self {
        Self {
            _follow: cx.observe(&voice, |_, _, cx| cx.notify()),
            voice,
            meter: None,
        }
    }
}

impl Render for Indicator {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui_kit::IntoElement {
        let palette = theme(cx).clone();
        let theme = &palette;
        let voice = self.voice.clone();
        let current = voice.read(cx).current();
        let current =
            current.map(|(editor, phase, failure)| (editor.clone(), phase, failure.cloned()));
        let shown = current.filter(|(editor, ..)| !(editor.is_shown)(cx));
        let Some((editor, phase, failure)) = shown else {
            self.meter = None;
            return div().into_any_element();
        };
        if self.meter.is_none() {
            self.meter = Some(cx.new(|cx| Meter::new(&voice, false, cx)));
        }
        let label = editor.label.clone();
        let label = label.unwrap_or_else(|| t("Untitled thread").into());
        let open = editor.open.clone();
        let opens = |button: Stateful<Div>| match open.clone() {
            Some(open) => button.on_click(move |_, _, cx| open(cx)),
            None => button.opacity(0.64).cursor_default(),
        };
        let face = ghost("voice-draft", 28., theme).rounded_full();
        let row = div()
            .id("voice-indicator")
            .occlude()
            .flex()
            .max_w_full()
            .items_center()
            .gap_1()
            .p(dp(2.) - px(1.))
            .m(px(-1.))
            .rounded_full()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .shadow(vec![
                crate::ui::css_shadow(gpui_kit::black().opacity(0.05), 10., 15., -3.),
                crate::ui::css_shadow(gpui_kit::black().opacity(0.05), 4., 6., -4.),
            ]);
        let row = match &failure {
            Some(failure) => {
                let named = div().min_w_0().truncate().child(label);
                let row = row.child(
                    opens(face)
                        .px(dp(11.))
                        .min_w_0()
                        .flex_shrink_1()
                        .child(named),
                );
                if failure.code == Some(Code::NoSpeech) {
                    row.child(heard_nothing(theme))
                } else {
                    let (voice, again) = (voice.clone(), editor.clone());
                    let retry: Act = Rc::new(move |_, cx| {
                        let editor = again.clone();
                        voice.update(cx, |voice, cx| voice.start(editor, cx));
                    });
                    let owner = &editor.owner;
                    row.child(failed_pill(
                        owner, failure, false, false, false, retry, theme,
                    ))
                }
            }
            None => {
                let line = div().h(dp(16.)).w(dp(64.)).flex_none();
                let line = line.children(self.meter.clone());
                let row = row.child(opens(face).px(dp(11.)).tip(label).child(line));
                let row = if phase == Phase::Recording {
                    let stop = voice.clone();
                    row.child(
                        ghost("voice-stop", 28., theme)
                            .w(dp(28.))
                            .rounded_full()
                            .tip(t("Stop voice input"))
                            .on_click(move |_, _, cx| stop.update(cx, |voice, cx| voice.stop(cx)))
                            .child(stop_glyph(theme)),
                    )
                } else {
                    let muted = theme.muted_foreground;
                    row.child(
                        div()
                            .flex()
                            .flex_none()
                            .size(dp(28.))
                            .items_center()
                            .justify_center()
                            .child(spinner("voice-indicator-spinner", 14., muted, cx)),
                    )
                };
                row.when(phase == Phase::PostProcessing, |row| {
                    row.child(skip(false, theme))
                })
            }
        };
        div()
            .absolute()
            .top(dp(12.))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .px_4()
            .child(row)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::bars;

    #[test]
    fn the_newest_level_stands_at_the_end_and_the_ends_dissolve() {
        let history = std::collections::VecDeque::from([0., 0., 0., 0.4]);
        let drawn = bars(&history, 3, false, false);
        assert_eq!(drawn[0], (0., 0.4));
        assert_eq!(drawn[2], (1., 1.));
        let faded = bars(&history, 3, true, false);
        assert_eq!((faded[0].1, faded[2].1), (0., 0.));
        // More bars than levels leaves the oldest ones at rest.
        assert_eq!(bars(&history, 6, false, false)[0], (0., 0.4));
    }
}
