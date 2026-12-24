//! The quit shortcut (`QuitHold.ts`, `QuitHoldOverlay.tsx`): Mod+Q quits at once, when it is held,
//! or on a second press, as the "Quit shortcut" setting says.

use std::time::{Duration, Instant};

use gpui_kit::{
    Context, FontWeight, IntoElement, KeyDownEvent, KeyUpEvent, ModifiersChangedEvent,
    ParentElement, Styled, Task, div, relative,
};
use serde_json::Value;

use super::Workspace;
use crate::prefs::dp;
use crate::theme::Theme;

const HOLD: Duration = Duration::from_millis(1200);
const DOUBLE_PRESS: Duration = Duration::from_millis(500);
/// Once held, quitting waits until the key is up or its repeats have stopped for this long, so
/// that the last of them cannot reach the next app.
const RELEASE_GRACE: Duration = Duration::from_millis(600);
const HINT_LINGER: Duration = Duration::from_millis(1200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Direct,
    Hold,
    DoublePress,
}

impl Mode {
    /// The setting was a switch once: on meant holding.
    fn read(setting: &Value) -> Self {
        match setting {
            Value::Bool(false) => Self::Direct,
            Value::String(mode) if mode == "direct" => Self::Direct,
            Value::String(mode) if mode == "double-click" => Self::DoublePress,
            _ => Self::Hold,
        }
    }
}

/// What a press comes to.
#[derive(Debug, PartialEq)]
enum Then {
    Quit,
    /// Shows the hint, and gives up after this long.
    Ask(Mode, Duration),
    /// Quits when no repeat follows for this long.
    QuitWhenQuiet(Duration),
    Nothing,
}

#[derive(Default)]
pub struct QuitShortcut {
    pressed: Option<Instant>,
    /// The mode the hint of a press that is still going on was shown for.
    asked: Option<Mode>,
    last_press: Option<Instant>,
    last_repeat: Option<Instant>,
    held_long_enough: bool,
    timer: Option<Task<()>>,
    hint: Option<Mode>,
    linger: Option<Task<()>>,
}

impl QuitShortcut {
    fn press(&mut self, mode: Mode, now: Instant) -> Then {
        let again = self
            .last_press
            .replace(now)
            .is_some_and(|last| now - last <= DOUBLE_PRESS);
        if again || mode == Mode::Direct {
            return Then::Quit;
        }
        self.pressed = Some(now);
        self.last_repeat = None;
        self.asked = Some(mode);
        Then::Ask(
            mode,
            if mode == Mode::Hold {
                HOLD + RELEASE_GRACE
            } else {
                DOUBLE_PRESS
            },
        )
    }

    fn repeat(&mut self, now: Instant) -> Then {
        let Some(pressed) = self.pressed else {
            return Then::Nothing;
        };
        let cadence = now - self.last_repeat.replace(now).unwrap_or(pressed);
        let long = self.asked == Some(Mode::Hold) && now - pressed >= HOLD;
        if !self.held_long_enough && !long {
            return Then::Nothing;
        }
        self.held_long_enough = true;
        // A slow repeat rate can be slower than the grace.
        Then::QuitWhenQuiet(RELEASE_GRACE.max(cadence * 2))
    }
}

impl Workspace {
    /// Whether the key was the shortcut's.
    pub(super) fn quit_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let keys = &event.keystroke;
        let held = self.quit.held_long_enough;
        let is_shortcut = keys.key.eq_ignore_ascii_case("q")
            && keys.modifiers.secondary(cx)
            && !keys.modifiers.alt
            && !keys.modifiers.shift;
        if !is_shortcut {
            if !event.is_held && !held {
                self.quit.last_press = None;
                self.end_quit_press(false, cx);
            }
            return held;
        }
        let now = Instant::now();
        let then = if event.is_held {
            self.quit.repeat(now)
        } else {
            self.end_quit_press(false, cx);
            let setting = crate::settings::store::client_value("confirmQuit", cx);
            self.quit.press(Mode::read(&setting), now)
        };
        match then {
            Then::Quit => cx.quit(),
            Then::Ask(mode, patience) => {
                self.quit.linger = None;
                self.quit.hint = Some(mode);
                self.quit.timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(patience).await;
                    let _ = this.update(cx, |this, cx| this.end_quit_press(false, cx));
                }));
                cx.notify();
            }
            Then::QuitWhenQuiet(quiet) => self.quit_after(quiet, cx),
            Then::Nothing => {}
        }
        true
    }

    fn quit_after(&mut self, quiet: Duration, cx: &mut Context<Self>) {
        self.quit.timer = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(quiet).await;
            cx.update(|cx| cx.quit());
        }));
    }

    pub(super) fn quit_key_up(&mut self, event: &KeyUpEvent, cx: &mut Context<Self>) {
        if !event.keystroke.key.eq_ignore_ascii_case("q") {
            return;
        }
        if self.quit.held_long_enough {
            cx.quit();
        }
        self.end_quit_press(true, cx);
    }

    pub(super) fn quit_modifiers(&mut self, event: &ModifiersChangedEvent, cx: &mut Context<Self>) {
        if self.quit.pressed.is_none() || event.modifiers.secondary(cx) {
            return;
        }
        if self.quit.held_long_enough {
            self.quit_after(RELEASE_GRACE, cx);
        } else {
            self.end_quit_press(true, cx);
        }
    }

    /// The hint of a double press outlives the first one's `released` keys, until its time is up.
    fn end_quit_press(&mut self, released: bool, cx: &mut Context<Self>) {
        let quit = &mut self.quit;
        quit.pressed = None;
        quit.held_long_enough = false;
        if released && quit.asked == Some(Mode::DoublePress) {
            return;
        }
        quit.timer = None;
        match quit.asked.take() {
            None => return,
            Some(Mode::Hold) => {
                quit.linger = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(HINT_LINGER).await;
                    let _ = this.update(cx, |this, cx| {
                        this.quit.hint = None;
                        cx.notify();
                    });
                }));
            }
            Some(_) => quit.hint = None,
        }
        cx.notify();
    }

    pub(super) fn quit_hint(&self, theme: &Theme) -> Option<impl IntoElement> {
        let shortcut = if cfg!(target_os = "macos") {
            "\u{2318}Q"
        } else {
            "Ctrl+Q"
        };
        let message = match self.quit.hint? {
            Mode::Hold => tr!(
                "Hold {shortcut} or press twice to quit",
                shortcut = shortcut
            ),
            _ => tr!("Press {shortcut} again to quit", shortcut = shortcut),
        };
        let pill = div()
            .rounded_full()
            .bg(theme.foreground.opacity(0.95))
            .px(dp(32.))
            .py(dp(16.))
            .text_size(dp(24.))
            .line_height(dp(32.))
            .font_weight(FontWeight::BOLD)
            .text_color(theme.background)
            .shadow_xl()
            .child(message);
        Some(
            div()
                .absolute()
                .top(relative(0.22))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(pill),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holding_quits_only_after_its_time_and_a_quick_second_press_at_once() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut quit = QuitShortcut::default();
        assert!(matches!(
            quit.press(Mode::Hold, start),
            Then::Ask(Mode::Hold, _)
        ));
        assert_eq!(quit.repeat(at(1100)), Then::Nothing);
        assert_eq!(quit.repeat(at(1220)), Then::QuitWhenQuiet(RELEASE_GRACE));

        let mut quit = QuitShortcut::default();
        quit.press(Mode::DoublePress, start);
        assert_eq!(quit.repeat(at(2000)), Then::Nothing);
        assert!(matches!(
            quit.press(Mode::DoublePress, at(2600)),
            Then::Ask(..)
        ));
        assert_eq!(quit.press(Mode::DoublePress, at(3000)), Then::Quit);
    }
}
