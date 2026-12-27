//! Where a search result leads (`scrollAndFocusSettingsTarget`): the row or section with its
//! title comes to the middle of the page, and a ring round it swells twice.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use gpui_kit::{
    AnyElement, App, Bounds, Hsla, IntoElement, Pixels, ScrollHandle, SharedString, Styled, Window,
    canvas, fill, point, px,
};

use super::widgets::fade;
use crate::prefs::dp;
use crate::theme::Theme;

const SCROLL: Duration = Duration::from_millis(300);
/// `settings-search-target-pulse 650ms ease-in-out 2`.
const PULSE: Duration = Duration::from_millis(650);

struct Target {
    title: SharedString,
    page: Option<ScrollHandle>,
    /// When the row was found, and how far the page scrolls from where it was.
    found: Option<(Instant, Pixels, Pixels)>,
}

thread_local! {
    static TARGET: RefCell<Option<Target>> = const { RefCell::new(None) };
    static FOLD: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// The "Advanced" fold a setting is in (`targetIds` of `AdvancedSettings`).
fn fold_of(id: &str) -> Option<&'static str> {
    Some(match id {
        "panel-animations" | "environment-identification" | "composer-context" => {
            "appearance-interface"
        }
        "separate-fonts" | "font-smoothing" => "typography",
        "skills-in-slash-menu" => "chat-composer",
        "browser-default-viewport" | "browser-default-zoom" | "browser-default-appearance" => {
            "browser"
        }
        "follow-change-request-templates" | "source-control-writer-model" => {
            "source-control-writing"
        }
        "thread-title-instructions" | "response-streaming" => "text-generation",
        "storage-worktrees" | "storage-worktree-keep-when" => "storage-worktrees",
        "worktree-submodules" => "worktree-creation",
        "voice-microphone"
        | "microphone-test"
        | "dictation-shortcut-mode"
        | "speech-silence-filtering"
        | "remove-filler-words"
        | "speech-streaming"
        | "speech-hardware"
        | "speech-models"
        | "transcription-test"
        | "speech-project-dictionary"
        | "speech-post-processing-model"
        | "speech-correction-word" => "voice-advanced",
        _ => return None,
    })
}

/// The fold to open before the page is drawn.
pub fn take_fold() -> Option<&'static str> {
    FOLD.take()
}

pub fn aim(id: &str, title: SharedString) {
    FOLD.set(fold_of(id));
    TARGET.set(Some(Target {
        title,
        page: None,
        found: None,
    }));
}

/// Leads a jump that is still under way to another row: a setting that stands under another
/// name on its page, or one that depends on something the page asks for first.
pub fn redirect(from: &str, to: SharedString) {
    TARGET.with_borrow_mut(|target| {
        if let Some(target) = target
            && target.found.is_none()
            && target.title == from
        {
            target.title = to;
        }
    });
}

/// The page being drawn is the one to scroll.
pub fn follow(page: &ScrollHandle) {
    TARGET.with_borrow_mut(|target| {
        if let Some(target) = target {
            target.page = Some(page.clone());
        }
    });
}

pub fn clear() {
    TARGET.set(None);
}

/// Whether the row or section of this title is wanted, so that a fold around it opens.
pub fn is_aimed_at(title: &str) -> bool {
    TARGET.with_borrow(|target| {
        (target.as_ref()).is_some_and(|target| target.found.is_none() && target.title == title)
    })
}

/// What finds and marks the row; goes in its `relative` box.
pub fn mark(title: &SharedString, theme: &Theme) -> Option<AnyElement> {
    let color = fade(theme.primary, 0.7);
    let here =
        TARGET.with_borrow(|target| (target.as_ref()).is_some_and(|target| target.title == *title));
    here.then(|| {
        canvas(
            |bounds, _, cx| scroll(bounds, cx),
            move |bounds, (), window, cx| pulse(bounds, color, window, cx),
        )
        .absolute()
        .inset_0()
        .into_any_element()
    })
}

fn eased(part: f32) -> f32 {
    let part = part.clamp(0., 1.);
    part * part * (3. - 2. * part)
}

fn scroll(row: Bounds<Pixels>, cx: &App) {
    TARGET.with_borrow_mut(|target| {
        let Some(target) = target else { return };
        let Some(page) = &target.page else { return };
        let from = page.offset();
        let (since, start, by) = *target.found.get_or_insert_with(|| {
            let middle = page.bounds().center().y - row.center().y;
            let to = (from.y + middle).clamp(-page.max_offset().y, px(0.));
            (Instant::now(), from.y, to - from.y)
        });
        let part = if cx.reduce_motion() {
            1.
        } else {
            since.elapsed().as_secs_f32() / SCROLL.as_secs_f32()
        };
        // A wheel or a key takes over once the page has arrived.
        if part <= 1. || cx.reduce_motion() {
            page.set_offset(point(from.x, start + by * eased(part)));
        }
    });
}

fn pulse(row: Bounds<Pixels>, color: Hsla, window: &mut Window, cx: &App) {
    let since = TARGET.with_borrow(|target| target.as_ref()?.found.map(|(since, ..)| since));
    let Some(since) = since else { return };
    let part = since.elapsed().as_secs_f32() / PULSE.as_secs_f32();
    if part >= 2. || cx.reduce_motion() {
        clear();
        return;
    }
    let up = 1. - (2. * part.fract() - 1.).abs();
    let width = dp(2.) * eased(up);
    let ring = fill(row, gpui_kit::transparent_black())
        .corner_radii(crate::theme::radius_xl())
        .border_widths(width)
        .border_color(color);
    window.paint_quad(ring);
    window.request_animation_frame();
}
