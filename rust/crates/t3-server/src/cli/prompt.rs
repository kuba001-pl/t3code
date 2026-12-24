//! Questions asked on the terminal, drawn and answered as `effect/cli`'s `Prompt` does.

use std::io::{IsTerminal as _, Write as _};

use crate::cloud::cli_token::LoginAction;

const ERASE_LINE: &str = "\x1b[2K";
const CURSOR_LEFT: &str = "\x1b[G";
const CURSOR_HIDE: &str = "\x1b[?25l";
const CURSOR_SHOW: &str = "\x1b[?25h";
const BEEP: &str = "\x07";

const BOLD: &str = "\x1b[1m";
const UNDERLINED: &str = "\x1b[4m";
const GREEN: &str = "\x1b[32m";
const WHITE: &str = "\x1b[37m";
const BRIGHT_BLACK: &str = "\x1b[90m";
const BRIGHT_CYAN: &str = "\x1b[96m";

struct Theme {
    colors: bool,
    checkbox_on: &'static str,
    checkbox_off: &'static str,
    tick: &'static str,
    ellipsis: &'static str,
    pointer: &'static str,
}

impl Theme {
    fn detect() -> Self {
        let no_color = std::env::var("NO_COLOR").is_ok_and(|value| !value.is_empty());
        let colors = std::io::stdout().is_terminal() && !no_color;
        if cfg!(windows) {
            Self {
                colors,
                checkbox_on: "[*]",
                checkbox_off: "[ ]",
                tick: "√",
                ellipsis: "...",
                pointer: "»",
            }
        } else {
            Self {
                colors,
                checkbox_on: "☒",
                checkbox_off: "☐",
                tick: "✔",
                ellipsis: "…",
                pointer: "›",
            }
        }
    }

    fn paint(&self, text: &str, styles: &[&str]) -> String {
        if self.colors {
            format!("{}{text}\x1b[0m", styles.concat())
        } else {
            text.to_owned()
        }
    }

    /// `renderPrompt`: the question with a symbol on each side and what follows it.
    fn question(&self, message: &str, submitted: bool, rest: &str) -> String {
        let (leading, trailing) = if submitted {
            (self.paint(self.tick, &[GREEN]), self.ellipsis)
        } else {
            (self.paint("?", &[BRIGHT_CYAN]), self.pointer)
        };
        let trailing = self.paint(trailing, &[BRIGHT_BLACK]);
        format!(
            "{leading} {} {trailing} {rest}",
            self.paint(message, &[BOLD])
        )
    }
}

/// Clears the rows `text` took on a terminal this wide, and the line the cursor is on.
fn erase(text: &str, columns: usize) -> String {
    let mut out = String::new();
    if columns == 0 {
        out.push_str("\x1b[2K\x1b[1G");
    } else {
        let rows: usize = text
            .split('\n')
            .map(|line| 1 + line.encode_utf16().count().saturating_sub(1) / columns)
            .sum();
        for row in 0..rows {
            out.push_str(ERASE_LINE);
            if row + 1 < rows {
                out.push_str("\x1b[1A");
            }
        }
        out.push_str(CURSOR_LEFT);
    }
    out + ERASE_LINE + CURSOR_LEFT
}

fn columns() -> usize {
    #[cfg(unix)]
    if let Ok(size) = rustix::termios::tcgetwinsize(std::io::stdout()) {
        return usize::from(size.ws_col);
    }
    0
}

/// Holds the terminal in raw mode, so keys arrive one by one and unseen.
struct Keys {
    #[cfg(unix)]
    before: Option<nix::sys::termios::Termios>,
    /// Whether the prompt hid the cursor.
    cursor_hidden: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Key {
    Enter,
    Up,
    Down,
    Tab,
    Space,
    Text(String),
    /// Leaves a question, as `Quit` does.
    Escape,
    /// Ctrl+C, Ctrl+D or the end of input. A key also beeps, as any unknown one does.
    Quit {
        pressed: bool,
    },
    Other,
}

impl Keys {
    fn open() -> Self {
        let mut keys = Self::raw();
        keys.cursor_hidden = true;
        keys
    }

    fn raw() -> Self {
        #[cfg(unix)]
        {
            use nix::sys::termios::{InputFlags, LocalFlags, SetArg, tcgetattr, tcsetattr};
            let input = std::io::stdin();
            let before = tcgetattr(&input).ok();
            if let Some(before) = &before {
                let mut raw = before.clone();
                raw.local_flags.remove(
                    LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::ISIG | LocalFlags::IEXTEN,
                );
                raw.input_flags.remove(InputFlags::ICRNL | InputFlags::IXON);
                let _ = tcsetattr(&input, SetArg::TCSADRAIN, &raw);
            }
            Self {
                before,
                cursor_hidden: false,
            }
        }
        #[cfg(not(unix))]
        Self {
            cursor_hidden: false,
        }
    }

    fn byte() -> Option<u8> {
        // Unbuffered, so what a later prompt or program should read stays unread.
        let mut byte = [0];
        #[cfg(unix)]
        let read = rustix::io::read(std::io::stdin(), &mut byte).ok();
        #[cfg(not(unix))]
        let read = std::io::stdin().read(&mut byte).ok();
        (read == Some(1)).then_some(byte[0])
    }

    /// Whether more input arrives soon enough to belong to an escape sequence.
    fn more() -> bool {
        Self::waits_for(50_000_000)
    }

    fn waits_for(nanoseconds: i64) -> bool {
        #[cfg(unix)]
        {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};
            let input = std::io::stdin();
            let mut waiting = [PollFd::new(&input, PollFlags::IN)];
            let limit = Timespec {
                tv_sec: 0,
                tv_nsec: nanoseconds,
            };
            poll(&mut waiting, Some(&limit)).is_ok_and(|ready| ready > 0)
        }
        #[cfg(not(unix))]
        {
            let _ = nanoseconds;
            false
        }
    }

    fn next() -> Key {
        let Some(first) = Self::byte() else {
            return Key::Quit { pressed: false };
        };
        match first {
            b'\r' | b'\n' => Key::Enter,
            b'\t' => Key::Tab,
            b' ' => Key::Space,
            3 | 4 => Key::Quit { pressed: true },
            0x1b => {
                if !Self::more() {
                    return Key::Escape;
                }
                match Self::byte() {
                    Some(b'[' | b'O') => loop {
                        match Self::byte() {
                            Some(b'A') => return Key::Up,
                            Some(b'B') => return Key::Down,
                            Some(b'0'..=b'9' | b';' | b'[') => {}
                            _ => return Key::Other,
                        }
                    },
                    _ => Key::Other,
                }
            }
            0..=0x1f | 0x7f => Key::Other,
            _ => {
                let length = match first {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xff => 4,
                    _ => 1,
                };
                let mut bytes = vec![first];
                while bytes.len() < length {
                    match Self::byte() {
                        Some(byte) => bytes.push(byte),
                        None => break,
                    }
                }
                Key::Text(String::from_utf8_lossy(&bytes).into_owned())
            }
        }
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(before) = &self.before {
            use nix::sys::termios::{SetArg, tcsetattr};
            let _ = tcsetattr(std::io::stdin(), SetArg::TCSADRAIN, before);
        }
        if self.cursor_hidden {
            show(CURSOR_SHOW);
        }
    }
}

fn show(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

/// `Prompt.Confirm`; `None` when the user left it without an answer.
pub fn confirm(message: &str, initial: bool) -> Option<bool> {
    let theme = Theme::detect();
    let hint = if initial { "(Y/n)" } else { "(y/N)" };
    let _keys = Keys::open();
    let hinted = theme.paint(hint, &[BRIGHT_BLACK]);
    show(&(CURSOR_HIDE.to_owned() + &theme.question(message, false, &hinted)));
    let answer = loop {
        match Keys::next() {
            Key::Enter => break initial,
            Key::Escape | Key::Quit { pressed: true } => {
                show(BEEP);
                return None;
            }
            Key::Quit { pressed: false } => return None,
            Key::Text(text) => match text.to_lowercase().as_str() {
                "y" | "t" => break true,
                "n" | "f" => break false,
                _ => show(BEEP),
            },
            _ => show(BEEP),
        }
    };
    let drawn = format!("? {message} {} {hint}", theme.pointer);
    let word = if answer { "yes" } else { "no" };
    show(&format!(
        "{}{}\n",
        erase(&drawn, columns()),
        theme.question(message, true, word)
    ));
    Some(answer)
}

/// The keys that matter while a sign-in waits for the browser: Enter opens it, H gives it up for a
/// code. Leaving with Ctrl+C or the end of input closes the channel. The thread ends soon after
/// the receiver is gone and then puts the terminal back.
pub fn login_actions() -> (
    tokio::sync::mpsc::UnboundedReceiver<LoginAction>,
    std::thread::JoinHandle<()>,
) {
    let (send, actions) = tokio::sync::mpsc::unbounded_channel();
    // Raw before the thread runs, so that no early key shows up.
    let keys = Keys::raw();
    let reader = std::thread::spawn(move || {
        let _keys = keys;
        while !send.is_closed() {
            if cfg!(unix) && !Keys::waits_for(100_000_000) {
                continue;
            }
            let sent = match Keys::next() {
                Key::Enter => send.send(LoginAction::OpenBrowser),
                Key::Text(text) if text.eq_ignore_ascii_case("h") => {
                    send.send(LoginAction::Headless)
                }
                Key::Escape | Key::Quit { .. } => return,
                _ => Ok(()),
            };
            if sent.is_err() {
                return;
            }
        }
    });
    (actions, reader)
}

pub struct Choice {
    pub title: String,
    pub description: Option<&'static str>,
    pub selected: bool,
}

/// The words of the choices about all choices.
pub struct SelectWords {
    pub all: &'static str,
    pub none: &'static str,
    pub invert: &'static str,
}

impl Default for SelectWords {
    fn default() -> Self {
        Self {
            all: "Select All",
            none: "Select None",
            invert: "Inverse Selection",
        }
    }
}

const META_CHOICES: usize = 2;

fn draw_choices(
    theme: &Theme,
    words: &SelectWords,
    choices: &[Choice],
    cursor: usize,
    plain: bool,
) -> String {
    let paint = |text: &str, styles: &[&str]| {
        if plain {
            text.to_owned()
        } else {
            theme.paint(text, styles)
        }
    };
    let title = |text: &str, index: usize| {
        if index == cursor {
            paint(text, &[UNDERLINED, BRIGHT_CYAN])
        } else {
            text.to_owned()
        }
    };
    let all = choices.iter().all(|choice| choice.selected);
    let first = title(if all { words.none } else { words.all }, 0);
    let mut lines = vec![
        format!("  {first}"),
        format!("  {}", title(words.invert, 1)),
    ];
    for (index, choice) in choices.iter().enumerate() {
        let index = index + META_CHOICES;
        let checkbox = if choice.selected {
            theme.checkbox_on
        } else {
            theme.checkbox_off
        };
        let checkbox = if index == cursor {
            paint(checkbox, &[BRIGHT_CYAN])
        } else {
            checkbox.to_owned()
        };
        let description = choice
            .description
            .filter(|_| index == cursor)
            .map(|text| paint(&format!("- {text}"), &[BRIGHT_BLACK]))
            .unwrap_or_default();
        lines.push(format!(
            "  {checkbox} {} {description}",
            title(&choice.title, index)
        ));
    }
    lines.join("\n")
}

/// `Prompt.MultiSelect` over at most eight choices, which fit one page; the chosen ones' indices,
/// or `None` when the user left it.
pub fn multi_select(
    message: &str,
    words: &SelectWords,
    mut choices: Vec<Choice>,
) -> Option<Vec<usize>> {
    let theme = Theme::detect();
    let _keys = Keys::open();
    let total = choices.len() + META_CHOICES;
    let mut cursor = 0;
    let mut clear = String::new();
    loop {
        show(&format!(
            "{clear}{CURSOR_HIDE}{}\n{}",
            theme.question(message, false, ""),
            draw_choices(&theme, words, &choices, cursor, false)
        ));
        let key = loop {
            match Keys::next() {
                Key::Escape | Key::Quit { pressed: true } => {
                    show(BEEP);
                    return None;
                }
                Key::Quit { pressed: false } => return None,
                Key::Other => show(BEEP),
                Key::Text(text) => match text.to_lowercase().as_str() {
                    "k" => break Key::Up,
                    "j" => break Key::Down,
                    _ => show(BEEP),
                },
                key => break key,
            }
        };
        let drawn = format!(
            "? {message} {} \n{}",
            theme.pointer,
            draw_choices(&theme, words, &choices, cursor, true)
        );
        clear = erase(&drawn, columns());
        match key {
            Key::Up => cursor = (cursor + total - 1) % total,
            Key::Down | Key::Tab => cursor = (cursor + 1) % total,
            Key::Space if cursor == 0 => {
                let all = choices.iter().all(|choice| choice.selected);
                choices.iter_mut().for_each(|choice| choice.selected = !all);
            }
            Key::Space if cursor == 1 => choices
                .iter_mut()
                .for_each(|choice| choice.selected = !choice.selected),
            Key::Space => {
                let choice = &mut choices[cursor - META_CHOICES];
                choice.selected = !choice.selected;
            }
            _ => break,
        }
    }
    let picked: Vec<usize> = (0..choices.len())
        .filter(|&index| choices[index].selected)
        .collect();
    let titles: Vec<&str> = picked
        .iter()
        .map(|&index| choices[index].title.as_str())
        .collect();
    show(&format!(
        "{clear}{} {}\n",
        theme.question(message, true, ""),
        theme.paint(&titles.join(", "), &[WHITE])
    ));
    Some(picked)
}
