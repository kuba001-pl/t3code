//! The "Custom…" snooze dialog (`CustomSnoozeDialog.tsx`): a date and time, or a duration, that
//! `resolveCustomSnooze` turns into the wake time. Opened from the sidebar row's snooze menu and
//! the palette's Snooze submenu; Snooze snoozes the thread, "Edit snooze options" opens
//! Settings → Threads.

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, BoxShadow, Context, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, deferred, div, point,
    px,
};
use t3_client::t3_protocol::common::ThreadId;

use crate::settings::widgets::{fade, field_bg, shadow_xs};
use crate::theme::{RADIUS, RADIUS_2XL, Theme};
use crate::time;
use crate::ui::{icon, theme};

const DAY_MS: i64 = 86_400_000;
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const WEEKDAYS: [&str; 7] = ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"];
const UNITS: [(Unit, &str); 3] = [
    (Unit::Minutes, "Minutes"),
    (Unit::Hours, "Hours"),
    (Unit::Days, "Days"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Date,
    Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unit {
    Minutes,
    Hours,
    Days,
}

impl Unit {
    fn ms(self) -> f64 {
        match self {
            Unit::Minutes => 60_000.,
            Unit::Hours => 3_600_000.,
            Unit::Days => DAY_MS as f64,
        }
    }
}

pub enum CustomSnoozeEvent {
    /// Closed without a choice (Cancel, Escape, the backdrop or the close button).
    Close,
    /// Snooze the threads until this ISO time.
    Snooze(Vec<ThreadId>, String),
    /// "Edit snooze options": Settings → Threads.
    EditOptions,
}

pub struct CustomSnooze {
    threads: Vec<ThreadId>,
    focus: FocusHandle,
    mode: Mode,
    /// The chosen local date (year, month 1-12, day).
    date: (i64, i64, i64),
    /// The month the calendar shows (year, month 1-12).
    month: (i64, i64),
    calendar_open: bool,
    time: Entity<InputState>,
    amount: Entity<InputState>,
    unit: Unit,
    unit_open: bool,
    error: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<CustomSnoozeEvent> for CustomSnooze {}

impl Focusable for CustomSnooze {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Local wall-clock milliseconds for an epoch time (the fixed offset `time` reads at startup).
fn local_ms(ms: i64) -> i64 {
    ms + time::local_offset() * 1000
}

fn local_date(ms: i64) -> (i64, i64, i64) {
    time::civil_from_days(local_ms(ms).div_euclid(DAY_MS))
}

/// `resolveCustomSnooze` for the date mode: the wake time if `time` is a valid `HH:MM` and the
/// moment is in the future.
fn resolve_date(date: (i64, i64, i64), time_text: &str, now_ms: i64) -> Option<String> {
    let bytes = time_text.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    let hour: i64 = time_text.get(0..2)?.parse().ok()?;
    let minute: i64 = time_text.get(3..5)?.parse().ok()?;
    if !bytes[..2].iter().chain(&bytes[3..]).all(u8::is_ascii_digit) || hour > 23 || minute > 59 {
        return None;
    }
    let local =
        time::days_from_civil(date.0, date.1, date.2) * DAY_MS + hour * 3_600_000 + minute * 60_000;
    let wake = local - time::local_offset() * 1000;
    (wake > now_ms).then(|| time::iso_from_ms(wake))
}

/// `resolveCustomSnooze` for the duration mode: a positive, finite amount of the unit from now.
fn resolve_duration(amount: &str, unit: Unit, now_ms: i64) -> Option<String> {
    let amount: f64 = amount.trim().parse().ok()?;
    if !amount.is_finite() || amount <= 0. {
        return None;
    }
    let wake = now_ms as f64 + amount * unit.ms();
    (wake.is_finite() && wake < 8.64e15 && wake as i64 > now_ms)
        .then(|| time::iso_from_ms(wake as i64))
}

fn date_label((year, month, day): (i64, i64, i64)) -> String {
    format!("{} {day}, {year}", &MONTHS[(month - 1) as usize][..3])
}

impl CustomSnooze {
    pub fn new(threads: Vec<ThreadId>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let initial = time::now_ms() + 3_600_000;
        let date = local_date(initial);
        let minutes = local_ms(initial).rem_euclid(DAY_MS) / 60_000;
        let clock = format!("{:02}:{:02}", minutes / 60, minutes % 60);
        let time = cx.new(|cx| InputState::new(window, cx).default_value(clock));
        let amount = cx.new(|cx| InputState::new(window, cx).default_value("2"));
        let subscriptions =
            [&time, &amount]
                .into_iter()
                .map(|input| {
                    cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                        match event {
                            InputEvent::Change => {
                                this.error = None;
                                cx.notify();
                            }
                            InputEvent::PressEnter { .. } => this.submit(window, cx),
                            _ => {}
                        }
                    })
                })
                .collect();
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            threads,
            focus,
            mode: Mode::Date,
            date,
            month: (date.0, date.1),
            calendar_open: false,
            time,
            amount,
            unit: Unit::Hours,
            unit_open: false,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    fn submit(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let now = time::now_ms();
        let until = match self.mode {
            Mode::Date => resolve_date(self.date, &self.time.read(cx).value(), now),
            Mode::Duration => resolve_duration(&self.amount.read(cx).value(), self.unit, now),
        };
        match until {
            Some(until) => cx.emit(CustomSnoozeEvent::Snooze(self.threads.clone(), until)),
            None => {
                self.error = Some(match self.mode {
                    Mode::Date => "Choose a valid date and time in the future.",
                    Mode::Duration => "Enter a positive duration.",
                });
                cx.notify();
            }
        }
    }

    fn step_amount(&mut self, delta: f64, window: &mut Window, cx: &mut Context<Self>) {
        let current: f64 = self.amount.read(cx).value().trim().parse().unwrap_or(0.);
        let next = (current + delta).max(0.);
        let text = if next.fract() == 0. {
            format!("{next:.0}")
        } else {
            format!("{next}")
        };
        self.amount
            .update(cx, |input, cx| input.set_value(text, window, cx));
        self.error = None;
        cx.notify();
    }

    fn label(text: &'static str, theme: &Theme) -> gpui_kit::Div {
        div()
            .text_sm()
            .line_height(px(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(text)
    }

    /// A `Field` frame (32px, `rounded-lg`, `border-input`), ringed while its input has focus.
    fn frame(theme: &Theme, focused: bool) -> gpui_kit::Div {
        div()
            .flex()
            .items_center()
            .w_full()
            .h(px(32.))
            .rounded(RADIUS)
            .border_1()
            .border_color(if focused { theme.ring } else { theme.input })
            .bg(field_bg(theme))
            .shadow(if focused {
                vec![BoxShadow {
                    color: theme.ring.opacity(0.24),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(0.),
                    spread_radius: px(4.),
                    inset: true,
                }]
            } else {
                shadow_xs(theme)
            })
            .text_sm()
            .text_color(theme.foreground)
    }

    fn toggle_group(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let dark = theme.is_dark();
        let toggle = |mode: Mode, label: &'static str, cx: &mut Context<Self>| {
            let active = self.mode == mode;
            let hover = theme.foreground;
            div()
                .id(label)
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .h(px(24.))
                .px(px(10.))
                .rounded(px(6.))
                .text_sm()
                .line_height(px(20.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .when(active, |toggle| {
                    toggle
                        .bg(if dark {
                            fade(theme.input, 0.72)
                        } else {
                            theme.background
                        })
                        .text_color(theme.foreground)
                })
                .when(!active, |toggle| {
                    toggle
                        .text_color(theme.muted_foreground)
                        .hover(move |style| style.text_color(hover))
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.mode = mode;
                    this.error = None;
                    this.calendar_open = false;
                    this.unit_open = false;
                    cx.notify();
                }))
        };
        div()
            .flex()
            .gap(px(2.))
            .p(px(2.))
            .rounded(RADIUS)
            .bg(fade(theme.input, 0.4))
            .child(toggle(Mode::Date, "Date and time", cx))
            .child(toggle(Mode::Duration, "Duration", cx))
            .into_any_element()
    }

    fn date_fields(
        &self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let hover = if theme.is_dark() {
            fade(theme.input, 0.64)
        } else {
            theme.accent
        };
        let trigger = div()
            .id("custom-snooze-date")
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(32.))
            .px(px(11.))
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.input)
            .bg(field_bg(theme))
            .shadow(shadow_xs(theme))
            .text_sm()
            .line_height(px(20.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(date_label(self.date))
            .child(icon("calendar", px(16.), theme.muted_foreground))
            .on_click(cx.listener(|this, _, _, cx| {
                this.calendar_open = !this.calendar_open;
                this.month = (this.date.0, this.date.1);
                cx.notify();
            }));
        let time_focused = self.time.read(cx).focus_handle(cx).is_focused(window);
        div()
            .flex()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(Self::label("Date", theme))
                    .child(
                        div()
                            .relative()
                            .child(trigger)
                            .children(self.calendar_open.then(|| self.calendar(theme, cx))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(Self::label("Time", theme))
                    .child(
                        Self::frame(theme, time_focused)
                            .pl(px(12.))
                            .pr(px(15.))
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.time)
                                        .appearance(false)
                                        .px_0()
                                        .h(px(26.))
                                        .text_sm(),
                                ),
                            )
                            .child(icon("clock", px(14.), theme.foreground)),
                    ),
            )
            .into_any_element()
    }

    /// `Calendar mode="single"` in its `PopoverPopup`: the month grid with outside days, days
    /// before today disabled and struck through, today marked with a dot.
    fn calendar(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let today = local_date(time::now_ms());
        let today_days = time::days_from_civil(today.0, today.1, today.2);
        let (year, month) = self.month;
        let first = time::days_from_civil(year, month, 1);
        // 1970-01-01 was a Thursday (getDay 4).
        let first_weekday = (first + 4).rem_euclid(7);
        let start = first - (first_weekday - time::week_starts_on()).rem_euclid(7);
        let next_first = if month == 12 {
            time::days_from_civil(year + 1, 1, 1)
        } else {
            time::days_from_civil(year, month + 1, 1)
        };
        let weeks = (next_first - start + 6) / 7;
        let selected = time::days_from_civil(self.date.0, self.date.1, self.date.2);
        let muted = fade(theme.muted_foreground, 0.72);
        let accent = theme.accent;
        let nav = |id: &'static str, name: &'static str, delta: i64, cx: &mut Context<Self>| {
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .size(px(36.))
                .rounded(RADIUS)
                .cursor_pointer()
                .hover(move |style| style.bg(accent))
                .child(icon(name, px(16.), theme.foreground.opacity(0.8)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let index = this.month.0 * 12 + this.month.1 - 1 + delta;
                    this.month = (index.div_euclid(12), index.rem_euclid(12) + 1);
                    cx.notify();
                }))
        };
        let prev = nav("snooze-month-prev", "chevron-left", -1, cx);
        let next = nav("snooze-month-next", "chevron-right", 1, cx);
        let weekday_row = div().flex().children((0..7).map(|column| {
            let weekday = (time::week_starts_on() + column).rem_euclid(7) as usize;
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(36.))
                .text_xs()
                .line_height(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted)
                .child(WEEKDAYS[weekday])
        }));
        let rows = (0..weeks).map(|week| {
            div().flex().children((0..7).map(|column| {
                let days = start + week * 7 + column;
                let (y, m, d) = time::civil_from_days(days);
                let disabled = days < today_days;
                let outside = (y, m) != (year, month);
                let is_selected = days == selected;
                let is_today = days == today_days;
                let color = if is_selected {
                    theme.primary_foreground
                } else if disabled || outside {
                    muted
                } else {
                    theme.foreground
                };
                let dot = if is_selected {
                    theme.background
                } else if disabled {
                    theme.foreground.opacity(0.3)
                } else {
                    theme.primary
                };
                div().py(px(1.)).child(
                    div()
                        .id(("snooze-day", days as u64))
                        .relative()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(36.))
                        .rounded(RADIUS)
                        .text_sm()
                        .line_height(px(20.))
                        .text_color(color)
                        .when(disabled, Styled::line_through)
                        .when(is_selected, |day| day.bg(theme.primary))
                        .when(!is_selected && !disabled, |day| {
                            day.cursor_pointer().hover(move |style| style.bg(accent))
                        })
                        .child(d.to_string())
                        .when(is_today, |day| {
                            day.child(
                                div()
                                    .absolute()
                                    .bottom(px(4.))
                                    .left(px(16.5))
                                    .size(px(3.))
                                    .rounded_full()
                                    .bg(dot),
                            )
                        })
                        .when(!disabled, |day| {
                            day.on_click(cx.listener(move |this, _, _, cx| {
                                this.date = (y, m, d);
                                this.month = (y, m);
                                this.calendar_open = false;
                                this.error = None;
                                cx.notify();
                            }))
                        }),
                )
            }))
        });
        deferred(
            div().absolute().top(px(36.)).left_0().child(
                crate::ui::popup(theme)
                    .id("custom-snooze-calendar")
                    .rounded(px(12.))
                    .p_2()
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.calendar_open = false;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .relative()
                            .flex()
                            .items_center()
                            .justify_between()
                            .h(px(36.))
                            .mb_1()
                            .child(prev)
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(format!("{} {year}", MONTHS[(month - 1) as usize])),
                            )
                            .child(next),
                    )
                    .child(weekday_row)
                    .children(rows),
            ),
        )
        .with_priority(2)
        .into_any_element()
    }

    fn duration_fields(
        &self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focused = self.amount.read(cx).focus_handle(cx).is_focused(window);
        let accent = theme.accent;
        let select_hover = if theme.is_dark() {
            fade(theme.input, 0.5)
        } else {
            fade(theme.accent, 0.5)
        };
        let stepper = |id: &'static str, name: &'static str, delta: f64, cx: &mut Context<Self>| {
            div()
                .id(id)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .w(px(38.))
                .h_full()
                .cursor_pointer()
                .hover(move |style| style.bg(accent))
                .child(icon(name, px(16.), theme.foreground))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.step_amount(delta, window, cx);
                }))
        };
        let unit_label = UNITS
            .iter()
            .find(|(unit, _)| *unit == self.unit)
            .map_or("Hours", |(_, label)| label);
        // `alignItemWithTrigger`: the chosen unit sits over the trigger's label.
        let chosen = UNITS
            .iter()
            .position(|(unit, _)| *unit == self.unit)
            .unwrap_or(1) as f32;
        let popup = self.unit_open.then(|| {
            deferred(
                div()
                    .absolute()
                    .top(px(-3. - 28. * chosen))
                    .left(px(-1.))
                    .child(
                        crate::ui::popup(theme)
                            .id("custom-snooze-units")
                            .w(px(223.))
                            .p_1()
                            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                this.unit_open = false;
                                cx.notify();
                            }))
                            .children(UNITS.iter().map(|(unit, label)| {
                                let unit = *unit;
                                div()
                                    .id(SharedString::from(format!("snooze-unit-{label}")))
                                    .flex()
                                    .items_center()
                                    .h(px(28.))
                                    .px_2()
                                    .rounded(px(4.))
                                    .text_sm()
                                    .line_height(px(20.))
                                    .text_color(theme.foreground)
                                    .cursor_pointer()
                                    .when(unit == self.unit, |item| item.bg(accent))
                                    .hover(move |style| style.bg(accent))
                                    .child(*label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.unit = unit;
                                        this.unit_open = false;
                                        this.error = None;
                                        cx.notify();
                                    }))
                            })),
                    ),
            )
            .with_priority(2)
        });
        div()
            .flex()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(Self::label("Snooze for", theme))
                    .child(
                        Self::frame(theme, focused)
                            .overflow_hidden()
                            .child(stepper("snooze-amount-down", "minus", -1., cx))
                            .child(
                                div().flex().flex_1().min_w_0().justify_center().child(
                                    Input::new(&self.amount)
                                        .appearance(false)
                                        .px_0()
                                        .h(px(26.))
                                        .text_sm()
                                        .text_center(),
                                ),
                            )
                            .child(stepper("snooze-amount-up", "plus", 1., cx)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(Self::label("Unit", theme))
                    .child(
                        div()
                            .relative()
                            .child(
                                Self::frame(theme, false)
                                    .id("custom-snooze-unit")
                                    .justify_between()
                                    .gap_2()
                                    .pl(px(11.))
                                    .pr(px(11.))
                                    .line_height(px(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .cursor_pointer()
                                    .hover(move |style| style.bg(select_hover))
                                    .child(unit_label)
                                    .child(icon("chevron-down", px(14.), theme.muted_foreground))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.unit_open = !this.unit_open;
                                        cx.notify();
                                    })),
                            )
                            .children(popup),
                    ),
            )
            .into_any_element()
    }

    fn footer(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let dark = theme.is_dark();
        let (accent, foreground) = (theme.accent, theme.foreground);
        let outline_hover = if dark {
            fade(theme.input, 0.64)
        } else {
            theme.accent.opacity(0.5)
        };
        let primary_hover = theme.primary_hover;
        let base = |id: &'static str| {
            div()
                .id(id)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .gap_2()
                .h(px(32.))
                .px(px(11.))
                .rounded(RADIUS)
                .border_1()
                .text_sm()
                .line_height(px(20.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_6()
            .py_4()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(0.72))
            .rounded_b(RADIUS_2XL - px(1.))
            .child(
                base("custom-snooze-options")
                    .mr_auto()
                    .border_color(gpui_kit::transparent_black())
                    .text_color(theme.muted_foreground)
                    .hover(move |style| style.bg(accent).text_color(foreground))
                    .child(icon("settings-2", px(16.), theme.muted_foreground))
                    .child("Edit snooze options")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(CustomSnoozeEvent::EditOptions))),
            )
            .child(
                base("custom-snooze-cancel")
                    .border_color(theme.input)
                    .bg(field_bg(theme))
                    .shadow(shadow_xs(theme))
                    .text_color(theme.foreground)
                    .hover(move |style| style.bg(outline_hover))
                    .child("Cancel")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(CustomSnoozeEvent::Close))),
            )
            .child(
                base("custom-snooze-submit")
                    .border_color(theme.primary)
                    .bg(theme.primary)
                    .shadow(vec![BoxShadow {
                        color: gpui_kit::white().opacity(0.16),
                        offset: point(px(0.), px(1.)),
                        blur_radius: px(0.),
                        spread_radius: px(0.),
                        inset: true,
                    }])
                    .text_color(theme.primary_foreground)
                    .hover(move |style| style.bg(primary_hover))
                    .child("Snooze")
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            )
            .into_any_element()
    }
}

impl Render for CustomSnooze {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let border: Hsla = if theme.is_dark() {
            gpui_kit::white().opacity(0.08)
        } else {
            theme.foreground.opacity(0.1)
        };
        let accent = theme.accent;
        let fields = match self.mode {
            Mode::Date => self.date_fields(&theme, window, cx),
            Mode::Duration => self.duration_fields(&theme, window, cx),
        };
        div()
            .id("custom-snooze")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .bg(crate::ui::backdrop(&theme))
            .occlude()
            .track_focus(&self.focus)
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(CustomSnoozeEvent::Close)),
            )
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    match event.keystroke.key.as_str() {
                        "escape" if this.calendar_open || this.unit_open => {
                            this.calendar_open = false;
                            this.unit_open = false;
                            cx.notify();
                        }
                        "escape" => cx.emit(CustomSnoozeEvent::Close),
                        "enter" => this.submit(window, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .id("custom-snooze-card")
                    .relative()
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(px(448.))
                    .rounded(RADIUS_2XL)
                    .border_1()
                    .border_color(border)
                    // `dialog-glass` is background/80 over the dimmed page; GPUI has no backdrop
                    // blur and paints shadows under translucent fills, so it is drawn opaque.
                    .bg(theme.background)
                    .shadow(vec![BoxShadow {
                        color: gpui_kit::black().opacity(0.65),
                        offset: point(px(0.), px(24.)),
                        blur_radius: px(64.),
                        spread_radius: px(-24.),
                        inset: false,
                    }])
                    .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .p_6()
                            .pb_3()
                            .child(
                                // `leading-snug` is 27.5px; the browser's fractional layout
                                // paints the card one row taller than 27.5 does here.
                                div()
                                    .text_xl()
                                    .line_height(px(28.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("Custom snooze"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .text_color(theme.muted_foreground)
                                    .child("Choose when snoozed threads return to your inbox."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .px_6()
                            .pt_1()
                            .pb_6()
                            .child(self.toggle_group(&theme, cx))
                            .child(fields)
                            .children(self.error.map(|error| {
                                div()
                                    .text_base()
                                    .line_height(px(24.))
                                    .text_color(theme.destructive)
                                    .child(error)
                            })),
                    )
                    .child(self.footer(&theme, cx))
                    .child(
                        div()
                            .id("custom-snooze-close")
                            .absolute()
                            .top_2()
                            .right_2()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(32.))
                            .rounded(RADIUS)
                            .cursor_pointer()
                            .hover(move |style| style.bg(accent))
                            .child(icon("x", px(16.), theme.muted_foreground))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(CustomSnoozeEvent::Close))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_resolve_from_now_and_reject_non_positive_amounts() {
        let now = time::parse_iso_ms("2026-12-17T10:00:00.000Z").unwrap();
        assert_eq!(
            resolve_duration("2", Unit::Hours, now).as_deref(),
            Some("2026-12-17T12:00:00.000Z")
        );
        assert_eq!(
            resolve_duration("1.5", Unit::Minutes, now).as_deref(),
            Some("2026-12-17T10:01:30.000Z")
        );
        assert_eq!(resolve_duration("0", Unit::Days, now), None);
        assert_eq!(resolve_duration("-1", Unit::Days, now), None);
        assert_eq!(resolve_duration("abc", Unit::Days, now), None);
        assert_eq!(resolve_duration("", Unit::Days, now), None);
    }

    #[test]
    fn dates_need_a_valid_future_clock_time() {
        let offset = time::local_offset() * 1000;
        let now = time::parse_iso_ms("2026-12-17T10:00:00.000Z").unwrap();
        let wake = resolve_date((2026, 12, 18), "09:30", now).unwrap();
        assert_eq!(
            time::parse_iso_ms(&wake).unwrap() + offset,
            time::parse_iso_ms("2026-12-18T09:30:00.000Z").unwrap()
        );
        assert_eq!(resolve_date((2026, 12, 16), "09:30", now), None);
        assert_eq!(resolve_date((2026, 12, 18), "24:00", now), None);
        assert_eq!(resolve_date((2026, 12, 18), "9:30", now), None);
        assert_eq!(resolve_date((2026, 12, 18), "", now), None);
    }

    #[test]
    fn date_labels_read_like_the_web() {
        assert_eq!(date_label((2026, 12, 17)), "Dec 17, 2026");
    }
}
