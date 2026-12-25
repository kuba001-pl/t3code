//! What `t3 update` draws while it works (`cli/updateProgress.ts`), on stderr.

use std::io::{IsTerminal as _, Write as _};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::host::release::Progress;

pub struct UpdateProgress {
    interactive: bool,
    color: bool,
    drawn: Mutex<Drawn>,
}

#[derive(Default)]
struct Drawn {
    stage: Option<std::mem::Discriminant<Progress>>,
    at: Option<Instant>,
    is_line_open: bool,
    is_download: bool,
}

fn columns() -> usize {
    match rustix::termios::tcgetwinsize(std::io::stderr()) {
        Ok(size) if size.ws_col > 0 => size.ws_col.into(),
        _ => 80,
    }
}

fn write(text: &str) {
    let _ = std::io::stderr().write_all(text.as_bytes());
}

/// `text` cut to what a line of the terminal holds.
fn fit(text: &str) -> String {
    text.chars().take(columns().saturating_sub(1)).collect()
}

impl UpdateProgress {
    pub fn new() -> Self {
        let is_set = |name: &str| std::env::var(name).is_ok_and(|value| !value.is_empty());
        let interactive =
            std::io::stderr().is_terminal() && std::env::var("TERM").as_deref() != Ok("dumb");
        Self {
            interactive,
            color: interactive && !is_set("NO_COLOR"),
            drawn: Mutex::default(),
        }
    }

    fn style(&self, code: u8, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    fn drawn(&self) -> MutexGuard<'_, Drawn> {
        self.drawn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn finish(&self) {
        let mut drawn = self.drawn();
        if std::mem::take(&mut drawn.is_line_open) {
            write(if drawn.is_download { "\n" } else { "\r\x1b[2K" });
        }
    }

    pub fn status(&self, message: &str) {
        self.finish();
        let line = format!("  {message}");
        if self.interactive {
            write(&format!("\r\x1b[2K{}", self.style(2, &fit(&line))));
        } else {
            write(&format!("{line}\n"));
        }
        let mut drawn = self.drawn();
        drawn.is_line_open = self.interactive;
        drawn.is_download = false;
    }

    pub fn heading(&self, message: &str, detail: &str) {
        self.finish();
        let detail = match detail {
            "" => String::new(),
            detail => format!(" {}", self.style(1, detail)),
        };
        write(&format!("  {}{detail}\n\n", self.style(2, message)));
    }

    pub fn success(&self, message: &str) {
        self.finish();
        write(&format!("  {}\n\n", self.style(32, message)));
    }

    pub fn report(&self, progress: Progress) {
        let stage = std::mem::discriminant(&progress);
        if self.drawn().stage.replace(stage) != Some(stage) {
            self.status(match progress {
                Progress::Download { .. } => "Downloading...",
                Progress::Extract => "Extracting T3 Code...",
                Progress::Validate => "Checking the new executable...",
                Progress::Cached => "Using the downloaded release...",
            });
        }
        let Progress::Download { received, total } = progress else {
            return;
        };
        let mut drawn = self.drawn();
        let is_early = drawn
            .at
            .is_some_and(|at| at.elapsed() < Duration::from_millis(100));
        if !self.interactive || (is_early && received != total) {
            return;
        }
        drawn.at = Some(Instant::now());
        let megabytes = |bytes: u64| {
            let tenths = bytes * 10 / (1024 * 1024);
            format!("{}.{}", tenths / 10, tenths % 10)
        };
        let columns = columns();
        let line = if total > 0 && columns >= 9 {
            let percent = usize::try_from(received * 100 / total)
                .unwrap_or(100)
                .min(100);
            let width = columns.saturating_sub(10).clamp(1, 32);
            let filled = percent * width / 100;
            let mut line = format!(
                "  {}{} {percent:>3}%",
                self.style(94, &"■".repeat(filled)),
                self.style(2, &"·".repeat(width - filled))
            );
            if columns >= 68 {
                let size = format!("{} / {} MB", megabytes(received), megabytes(total));
                line += &format!("  {}", self.style(2, &size));
            }
            line
        } else {
            fit(&format!("  {} MB", megabytes(received)))
        };
        write(&format!("\r\x1b[2K{line}"));
        drawn.is_line_open = true;
        drawn.is_download = true;
    }
}
