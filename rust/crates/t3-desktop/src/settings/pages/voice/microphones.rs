//! The order microphones are used in (`MicrophoneOrderList.tsx`), and the test that records one
//! and plays it back (`MicrophoneTest.tsx`).

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Div, Entity, InteractiveElement as _,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement as _, Pixels, Render, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Task, Window, canvas, div, px, relative,
};
use serde_json::Value;

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row, fade};
use crate::settings::{SettingsView, title};
use crate::sound::Output;
use crate::theme::Theme;
use crate::ui::{Tipped as _, icon};
use crate::voice::consent::order;
use crate::voice::microphone::{self, Heard, Loss, OpenError};
use crate::voice::{microphones, save_microphones};

/// How often the list looks for microphones that came or went.
const LOOK: Duration = Duration::from_secs(2);
const LENGTH: Duration = Duration::from_secs(10);
const RATE: u32 = 16_000;
/// `timeupdate`.
const TICK: Duration = Duration::from_millis(250);
const BARS: usize = 24;
/// The pointer's travel that turns a press into a drag.
const TRAVEL: Pixels = px(4.);

struct Drag {
    from: usize,
    start: Pixels,
    by: Pixels,
    moving: bool,
}

#[derive(Default)]
pub struct Microphones {
    pub devices: Vec<Value>,
    listing: Option<Task<()>>,
    drag: Option<Drag>,
    /// How far one row lies below the one before it.
    pitch: Rc<Cell<Pixels>>,
    test: Option<Entity<Test>>,
}

/// Looks for microphones while the list is on screen.
pub fn follow(view: &mut SettingsView, is_open: bool, cx: &mut Context<SettingsView>) {
    if !is_open {
        view.voice.microphones.listing = None;
    } else if view.voice.microphones.listing.is_none() {
        list(view, cx);
    }
}

fn list(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    view.voice.microphones.listing = Some(cx.spawn(async move |this, cx| {
        loop {
            let devices = crate::voice::list_microphones(cx).await.unwrap_or_default();
            let shown = this.update(cx, |this, cx| {
                if this.voice.microphones.devices != devices {
                    let order = microphones(cx);
                    let next = order::remember(&order, &devices);
                    this.voice.microphones.devices = devices;
                    if next != order {
                        save_microphones(next, cx);
                    }
                    cx.notify();
                }
            });
            if shown.is_err() {
                return;
            }
            cx.background_executor().timer(LOOK).await;
        }
    }));
}

/// Where the dragged row would land.
fn landing(drag: &Drag, pitch: Pixels, count: usize) -> usize {
    let steps = (drag.by / pitch.max(px(1.))).round() as isize;
    let to = drag.from.saturating_add_signed(steps);
    to.min(count.saturating_sub(1))
}

fn drop_row(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let microphones_ = &mut view.voice.microphones;
    let pitch = microphones_.pitch.get();
    if let Some(drag) = microphones_.drag.take().filter(|drag| drag.moving) {
        let order = microphones(cx);
        let to = landing(&drag, pitch, order.len());
        if to != drag.from {
            save_microphones(order::moved(&order, drag.from, to), cx);
        }
    }
    cx.notify();
}

/// Follows the pointer anywhere in the window while a row is held.
fn follow_pointer(cx: &Context<SettingsView>) -> AnyElement {
    let (moved, dropped) = (cx.weak_entity(), cx.weak_entity());
    canvas(
        |_, _, _| {},
        move |_, (), window, _| {
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase.capture() {
                    let _ = moved.update(cx, |view, cx| {
                        if let Some(drag) = &mut view.voice.microphones.drag {
                            drag.by = event.position.y - drag.start;
                            drag.moving |= drag.by.abs() >= TRAVEL;
                            cx.notify();
                        }
                    });
                }
            });
            window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                if phase.capture() {
                    let _ = dropped.update(cx, drop_row);
                }
            });
        },
    )
    .absolute()
    .size_0()
    .into_any_element()
}

fn order_list(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let state = &view.voice.microphones;
    let order = microphones(cx);
    let count = order.len();
    let used = order::preferred(&order, &state.devices)
        .map(order::key)
        .unwrap_or_default();
    let known = !state.devices.is_empty();
    let stacked = widgets::is_narrow();
    let pitch = state.pitch.get();
    let held = state.drag.as_ref().filter(|drag| drag.moving);
    let landing = held.map(|drag| (drag.from, landing(drag, pitch, count), drag.by));
    let success = gpui_kit::Hsla::from(gpui_kit::rgb(0x00_bc_7d));
    let muted = theme.muted_foreground;
    let line = fade(theme.border, 0.6);
    let rows = order.iter().enumerate().map(|(index, entry)| {
        let key = order::key(entry);
        let is_device = !order::is_default(entry);
        let device = state
            .devices
            .iter()
            .find(|device| is_device && device["deviceId"] == *key);
        let label = |from: Option<&Value>| {
            let label = from.and_then(|from| from["label"].as_str());
            label.filter(|label| !label.is_empty()).map(str::to_owned)
        };
        let name = if is_device {
            label(Some(entry))
                .or_else(|| label(device))
                .unwrap_or_else(|| t("Saved microphone").to_owned())
        } else {
            t("System default").to_owned()
        };
        let mark = if key == used {
            Some(
                div()
                    .px_1()
                    .rounded(dp(4.))
                    .bg(success.opacity(0.12))
                    .text_color(theme.success_foreground)
                    .child(t("In use")),
            )
        } else if is_device && known && device.is_none() {
            Some(div().text_color(muted).child(t("Not connected")))
        } else {
            None
        };
        let mark = mark.map(|mark| {
            let mark = mark.text_size(dp(11.)).line_height(dp(16.));
            div().flex().flex_none().child(mark)
        });
        let step = |glyph: &'static str, to: Option<usize>, cx: &mut Context<SettingsView>| {
            let id = SharedString::from(format!("microphone-{glyph}-{index}"));
            let button = widgets::ghost_muted_button(id, Some(glyph), None, 24., theme);
            match to {
                Some(to) => button.on_click(cx.listener(move |_, _, _, cx| {
                    save_microphones(order::moved(&microphones(cx), index, to), cx);
                    cx.notify();
                })),
                None => button.opacity(0.64).cursor_default(),
            }
        };
        let last = index + 1 == count;
        let up = step("arrow-up", index.checked_sub(1), cx);
        let down = step("arrow-down", (!last).then_some(index + 1), cx);
        let forget = if is_device {
            let id = SharedString::from(format!("microphone-forget-{index}"));
            widgets::ghost_muted_button(id, Some("x"), None, 24., theme)
                .on_click(cx.listener(move |_, _, _, cx| {
                    let mut order = microphones(cx);
                    order.remove(index);
                    save_microphones(order, cx);
                    cx.notify();
                }))
                .into_any_element()
        } else {
            div().size(dp(24.)).into_any_element()
        };
        let ink = theme.foreground;
        let grip = div()
            .id(SharedString::from(format!("microphone-grip-{index}")))
            .flex()
            .flex_none()
            .size(dp(24.))
            .items_center()
            .justify_center()
            .cursor_grab()
            .child(
                icon("grip-vertical", dp(14.), fade(muted, 0.7))
                    .hover(move |style| style.text_color(ink)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.voice.microphones.drag = Some(Drag {
                        from: index,
                        start: event.position.y,
                        by: px(0.),
                        moving: false,
                    });
                    cx.notify();
                }),
            );
        let dragged = landing.is_some_and(|(from, ..)| from == index);
        // The others make room for the row that is held.
        let shift = match landing {
            Some((from, _, by)) if from == index => {
                let up = pitch * -(index as f32);
                let down = pitch * (count - 1 - index) as f32;
                by.clamp(up, down)
            }
            Some((from, to, _)) if (from + 1..=to).contains(&index) => -pitch,
            Some((from, to, _)) if (to..from).contains(&index) => pitch,
            _ => px(0.),
        };
        let place = state.pitch.clone();
        let buttons = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(2.))
            .child(up)
            .child(down)
            .child(forget);
        let number = div()
            .flex_none()
            .w(dp(16.))
            .text_xs()
            .line_height(dp(16.))
            .text_color(muted)
            .child((index + 1).to_string());
        let text = div()
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.foreground)
            .child(name);
        let row = div()
            .relative()
            .top(shift)
            .flex()
            .items_center()
            .gap(dp(8.))
            .py(dp(6.))
            .pl_3()
            .pr(dp(6.))
            .when(!last && !dragged, |row| row.border_b_1().border_color(line))
            .when(index == 0 && count > 1, |row| {
                row.child(
                    canvas(
                        move |bounds: Bounds<Pixels>, _, _| place.set(bounds.size.height),
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                )
            })
            .child(number);
        let row = if stacked {
            row.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(text)
                    .children(mark),
            )
            .child(buttons)
        } else {
            row.child(text.min_w_0())
                .child(div().flex().flex_1().children(mark))
                .child(grip)
                .child(buttons)
        };
        if dragged {
            let shadow = [
                crate::ui::css_shadow(gpui_kit::black().opacity(0.1), 4., 6., -1.),
                crate::ui::css_shadow(gpui_kit::black().opacity(0.1), 2., 4., -2.),
            ];
            let row = row.rounded(dp(8.)).bg(theme.background);
            gpui_kit::deferred(row.shadow(shadow.to_vec())).into_any_element()
        } else {
            row.into_any_element()
        }
    });
    let rows: Vec<AnyElement> = rows.collect();
    div()
        .relative()
        .flex()
        .flex_col()
        .rounded(dp(8.))
        .border_1()
        .border_color(line)
        .children(rows)
        .when(state.drag.is_some(), |list| list.child(follow_pointer(cx)))
        .into_any_element()
}

pub fn order_row(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let list = order_list(view, theme, cx);
    let refresh = widgets::outline_button("voice-refresh-microphones", None, "", false, theme)
        .w(dp(28.))
        .px_0()
        .child(icon("refresh-cw", dp(16.), theme.muted_foreground))
        .tip(t("Refresh microphones"))
        .on_click(cx.listener(|this, _, _, cx| list_again(this, cx)));
    Row::new(title("voice-microphone"))
        .description(t(
            "Voice input uses the first connected microphone in this list.",
        ))
        .control(refresh)
        .children(div().mt_3().pb_2().child(list))
        .render(theme)
}

fn list_again(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    list(view, cx);
}

/// The test of the microphone that would be used, started over when that changes.
pub fn test_row(view: &mut SettingsView, cx: &mut Context<SettingsView>) -> Entity<Test> {
    let order = microphones(cx);
    let state = &mut view.voice.microphones;
    let id = order::preferred(&order, &state.devices)
        .map(order::key)
        .unwrap_or_default();
    if let Some(test) = &state.test
        && test.read(cx).microphone == id
    {
        return test.clone();
    }
    let test = cx.new(|_| Test::new(id.to_owned()));
    state.test = Some(test.clone());
    test
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Starting,
    Recording,
    Ready,
}

/// Records a few seconds and plays them back here. No machine and no provider takes part, so
/// silence points at the microphone.
pub struct Test {
    microphone: String,
    phase: Phase,
    error: Option<&'static str>,
    levels: VecDeque<f32>,
    seconds: u64,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    run: Option<Task<()>>,
    samples: Rc<Vec<i16>>,
    /// Only while the recording plays.
    output: Option<Output>,
    from: f64,
    playing: Option<Task<()>>,
    failed: bool,
    track: Rc<Cell<Bounds<Pixels>>>,
    held: bool,
}

fn time(seconds: f64) -> String {
    let whole = seconds.max(0.) as u64;
    format!("{}:{:02}", whole / 60, whole % 60)
}

impl Test {
    fn new(microphone: String) -> Self {
        Self {
            microphone,
            phase: Phase::Idle,
            error: None,
            levels: std::iter::repeat_n(0., BARS).collect(),
            seconds: 0,
            stop: None,
            run: None,
            samples: Rc::default(),
            output: None,
            from: 0.,
            playing: None,
            failed: false,
            track: Rc::default(),
            held: false,
        }
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        let microphone = std::mem::take(&mut self.microphone);
        self.pause(cx);
        *self = Self::new(microphone);
        cx.notify();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.reset(cx);
        self.phase = Phase::Starting;
        let id = self.microphone.clone();
        let (stop, mut stopped) = tokio::sync::oneshot::channel();
        self.stop = Some(stop);
        self.run = Some(cx.spawn(async move |this, cx| {
            let opened = microphone::open(id, true).await;
            let (microphone, mut heard) = match opened {
                Ok(Ok(opened)) => opened,
                refused => {
                    let message = match refused {
                        Ok(Err(OpenError::Blocked)) => t(
                            "Microphone access is required for voice input. Allow access in your browser or system settings and try again.",
                        ),
                        Ok(Err(OpenError::Missing)) => t("No microphone found."),
                        _ => t("Could not access the microphone."),
                    };
                    let _ = this.update(cx, |this, cx| this.end(Some(message), Vec::new(), cx));
                    return;
                }
            };
            let begun = Instant::now();
            let begins = this.update(cx, |this, cx| {
                this.phase = Phase::Recording;
                cx.notify();
            });
            if begins.is_err() {
                return;
            }
            let mut limit = cx.background_executor().timer(LENGTH);
            let mut samples: Vec<i16> = Vec::new();
            let mut stopping = false;
            loop {
                let next = tokio::select! {
                    next = heard.recv() => next,
                    _ = &mut stopped, if !stopping => {
                        stopping = true;
                        microphone.stop();
                        continue;
                    }
                    () = &mut limit, if !stopping => {
                        stopping = true;
                        microphone.stop();
                        continue;
                    }
                };
                match next {
                    Some(Heard::Samples(heard)) => {
                        samples.extend(heard.iter().map(|sample| (sample * 32767.) as i16));
                    }
                    Some(Heard::Level(level)) => {
                        let seconds = begun.elapsed().as_secs().min(LENGTH.as_secs());
                        let _ = this.update(cx, |this, cx| {
                            this.levels.pop_front();
                            this.levels.push_back(level);
                            this.seconds = seconds;
                            cx.notify();
                        });
                    }
                    Some(Heard::Ended) => {
                        let _ = this.update(cx, |this, cx| this.end(None, samples, cx));
                        return;
                    }
                    Some(Heard::Lost(Loss::Disconnected)) => {
                        let message = t("The microphone disconnected.");
                        let _ = this.update(cx, |this, cx| this.end(Some(message), samples, cx));
                        return;
                    }
                    Some(Heard::Lost(Loss::Failed)) | None => {
                        let message = t("Could not record microphone audio. Try again.");
                        let _ = this.update(cx, |this, cx| this.end(Some(message), Vec::new(), cx));
                        return;
                    }
                }
            }
        }));
        cx.notify();
    }

    fn end(&mut self, error: Option<&'static str>, samples: Vec<i16>, cx: &mut Context<Self>) {
        self.stop = None;
        self.phase = if samples.is_empty() {
            self.error = error.or(Some(t("No audio was recorded. Try again.")));
            Phase::Idle
        } else {
            self.error = error;
            Phase::Ready
        };
        self.samples = Rc::new(samples);
        cx.notify();
    }

    fn duration(&self) -> f64 {
        self.samples.len() as f64 / f64::from(RATE)
    }

    fn position(&self) -> f64 {
        let played = self.output.as_ref().map_or(0., Output::played);
        (self.from + played).min(self.duration())
    }

    fn pause(&mut self, cx: &mut Context<Self>) {
        self.from = self.position();
        self.playing = None;
        if let Some(output) = self.output.take() {
            // Closing a device can take a moment.
            cx.background_spawn(async move { drop(output) }).detach();
        }
        cx.notify();
    }

    fn play(&mut self, cx: &mut Context<Self>) {
        self.failed = false;
        if self.from >= self.duration() {
            self.from = 0.;
        }
        self.playing = Some(cx.spawn(async move |this, cx| {
            let open = async { Output::open(RATE, 1) };
            let output = cx.background_spawn(open).await;
            let plays = this.update(cx, |this, cx| {
                this.failed = output.is_none();
                this.output = output;
                this.fill();
                cx.notify();
                !this.failed
            });
            let mut goes_on = plays.unwrap_or(false);
            while goes_on {
                cx.background_executor().timer(TICK).await;
                let ended = this.update(cx, |this, cx| {
                    let output = this.output.as_ref();
                    let ended = output.is_none_or(|output| output.finished() || output.failed());
                    if ended {
                        this.pause(cx);
                    }
                    cx.notify();
                    ended
                });
                goes_on = ended.is_ok_and(|ended| !ended);
            }
            let _ = this.update(cx, |this, _| this.playing = None);
        }));
        cx.notify();
    }

    fn fill(&self) {
        if let Some(output) = &self.output {
            let from = (self.from * f64::from(RATE)) as usize;
            output.clear();
            output.push(self.samples.get(from..).unwrap_or_default());
            output.complete();
        }
    }

    fn seek(&mut self, to: f64, cx: &mut Context<Self>) {
        self.from = to.clamp(0., self.duration());
        self.fill();
        cx.notify();
    }

    fn slide(&mut self, at: Pixels, cx: &mut Context<Self>) {
        let track = self.track.get();
        let share = f64::from((at - track.left()) / track.size.width.max(px(1.)));
        self.seek(share.clamp(0., 1.) * self.duration(), cx);
    }

    fn slider(&self, theme: &Theme, cx: &mut Context<Self>) -> Stateful<Div> {
        let duration = self.duration();
        let share = if duration > 0. {
            (self.position() / duration) as f32
        } else {
            0.
        };
        let track = self.track.clone();
        let pointer = self.held.then(|| {
            let (moved, dropped) = (cx.weak_entity(), cx.weak_entity());
            canvas(
                |_, _, _| {},
                move |_, (), window, _| {
                    window.on_mouse_event(move |event: &MouseMoveEvent, _, _, cx| {
                        let _ = moved.update(cx, |this, cx| {
                            if this.held {
                                this.slide(event.position.x, cx);
                            }
                        });
                    });
                    window.on_mouse_event(move |_: &MouseUpEvent, _, _, cx| {
                        let _ = dropped.update(cx, |this, cx| {
                            this.held = false;
                            cx.notify();
                        });
                    });
                },
            )
            .absolute()
            .size_0()
        });
        let ring = theme.ring;
        div()
            .id("microphone-position")
            .tab_index(0)
            .relative()
            .flex_1()
            .min_w_0()
            .h(dp(4.))
            .rounded_full()
            .cursor_pointer()
            .bg(theme.muted)
            .focus_visible(move |style| {
                style.shadow(vec![gpui_kit::BoxShadow {
                    color: ring,
                    offset: gpui_kit::Point::default(),
                    blur_radius: px(0.),
                    spread_radius: dp(2.),
                    inset: false,
                }])
            })
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                let duration = this.duration();
                let by = match event.keystroke.key.as_str() {
                    "right" | "up" => 0.01,
                    "left" | "down" => -0.01,
                    "pageup" => duration / 10.,
                    "pagedown" => -duration / 10.,
                    "home" => -duration,
                    "end" => duration,
                    _ => return,
                };
                cx.stop_propagation();
                this.seek(this.position() + by, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.held = true;
                    this.slide(event.position.x, cx);
                }),
            )
            .child(
                canvas(move |bounds, _, _| track.set(bounds), |_, (), _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .h_full()
                    .w(relative(share))
                    .rounded_full()
                    .bg(theme.primary),
            )
            .child(
                div().absolute().top(dp(-3.)).left_0().right(dp(10.)).child(
                    div()
                        .relative()
                        .left(relative(share))
                        .size(dp(10.))
                        .rounded_full()
                        .bg(theme.primary),
                ),
            )
            .children(pointer)
    }

    fn panel(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let muted = theme.muted_foreground;
        let words = |text: &'static str, color| {
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .line_height(dp(16.))
                .text_color(color)
                .child(text)
        };
        let clock = |text: String| {
            div()
                .flex_none()
                .text_xs()
                .line_height(dp(16.))
                .text_color(muted)
                .child(text)
        };
        let plays = self.phase == Phase::Ready && self.error.is_none();
        let content: Vec<AnyElement> = match self.phase {
            _ if self.error.is_some() => {
                let message = self.error.unwrap_or_default();
                vec![words(message, theme.destructive).into_any_element()]
            }
            Phase::Idle => return None,
            Phase::Starting => {
                vec![
                    words(t("Opening microphone…"), muted)
                        .truncate()
                        .into_any_element(),
                ]
            }
            Phase::Recording => vec![
                div()
                    .flex_none()
                    .size(dp(6.))
                    .rounded_full()
                    .bg(theme.destructive)
                    .into_any_element(),
                waveform(&self.levels, theme.foreground).into_any_element(),
                div().flex_1().into_any_element(),
                clock(format!(
                    "{} / {}",
                    time(self.seconds as f64),
                    time(LENGTH.as_secs_f64())
                ))
                .into_any_element(),
            ],
            Phase::Ready => {
                let playing = self.playing.is_some();
                let glyph = if playing { "pause" } else { "play" };
                let toggle = widgets::outline_button("microphone-play", None, "", false, theme)
                    .w(dp(28.))
                    .px_0()
                    .rounded_full()
                    .child(icon(glyph, dp(16.), muted))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if playing {
                            this.pause(cx);
                        } else {
                            this.play(cx);
                        }
                    }));
                let position = format!("{} / {}", time(self.position()), time(self.duration()));
                let track = if self.failed {
                    let failed = t("Could not play this recording. Try recording again.");
                    words(failed, theme.destructive).into_any_element()
                } else {
                    self.slider(theme, cx).into_any_element()
                };
                vec![
                    toggle.into_any_element(),
                    track,
                    clock(position).into_any_element(),
                ]
            }
        };
        let close = widgets::ghost_muted_button("microphone-close", Some("x"), None, 28., theme)
            .on_click(cx.listener(|this, _, _, cx| this.reset(cx)));
        Some(
            div()
                .mt_3()
                .mb_2()
                .flex()
                .min_h(dp(40.))
                .items_center()
                .gap_3()
                .py_1()
                .pr_1()
                .pl(dp(if plays { 4. } else { 12. }))
                .rounded(dp(8.))
                .border_1()
                .border_color(fade(theme.border, 0.6))
                .bg(fade(theme.muted, 0.3))
                .children(content)
                .child(close)
                .into_any_element(),
        )
    }
}

/// `VoiceWaveform`.
fn waveform(levels: &VecDeque<f32>, ink: gpui_kit::Hsla) -> impl IntoElement + use<> {
    let levels = levels.clone();
    canvas(
        |_, _, _| {},
        move |bounds, (), window, cx: &mut App| {
            let (bar, pitch) = (dp(2.), dp(4.));
            let still = cx.reduce_motion();
            let left = bounds.right() - pitch * levels.len() as f32 + (pitch - bar);
            for (index, level) in levels.iter().enumerate() {
                let scale = if still { 0.4 } else { level.max(0.2) };
                let height = bounds.size.height * scale;
                let top = bounds.top() + (bounds.size.height - height) / 2.;
                let place = Bounds::new(
                    gpui_kit::point(left + pitch * index as f32, top),
                    gpui_kit::size(bar, height),
                );
                let quad = gpui_kit::fill(place, ink.opacity(0.3 + level * 0.55));
                window.paint_quad(quad.corner_radii(bar / 2.));
            }
        },
    )
    .flex_none()
    .w(dp(96.))
    .h(dp(16.))
}

impl Render for Test {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = crate::ui::theme(cx).clone();
        let theme = &palette;
        let busy = matches!(self.phase, Phase::Recording | Phase::Starting);
        let (glyph, label) = match self.phase {
            Phase::Recording | Phase::Starting => ("square", t("Stop")),
            Phase::Ready => ("rotate-ccw", t("Record again")),
            Phase::Idle => ("mic", t("Record")),
        };
        let control = widgets::outline_button("microphone-test", Some(glyph), label, false, theme);
        let control = if self.phase == Phase::Starting {
            control.opacity(0.64).cursor_default()
        } else {
            control.on_click(cx.listener(move |this, _, _, cx| {
                if busy {
                    if let Some(stop) = this.stop.take() {
                        let _ = stop.send(());
                    }
                } else {
                    this.start(cx);
                }
            }))
        };
        let row = Row::new(title("microphone-test"))
            .description(t(
                "Record ten seconds and play it back. The audio stays on this device.",
            ))
            .control(control);
        match self.panel(theme, cx) {
            Some(panel) => row.children(panel),
            None => row,
        }
        .render(theme)
    }
}
