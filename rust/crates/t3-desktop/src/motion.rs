//! How far open a panel is while it slides (`panelAnimations.ts`).

use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{AnyElement, App, IntoElement, ParentElement, Pixels, Styled, Window, div};

use crate::toast::cubic_bezier;

/// `panelAnimationDurationMs`: zero turns the movement off, as
/// does a system that asks for less of it.
pub fn panel_duration(cx: &mut App) -> Duration {
    if cx.reduce_motion() {
        return Duration::ZERO;
    }
    let saved = crate::settings::store::client_value("panelAnimationDurationMs", cx);
    Duration::from_millis(saved.as_u64().unwrap_or_default().min(400))
}

/// A panel at the window's edge, of which `share` shows. It stays put, so it uncovers the page
/// instead of moving over it.
pub fn sliding(width: Pixels, share: f32, panel: AnyElement) -> AnyElement {
    div()
        .flex()
        .flex_none()
        .justify_end()
        .h_full()
        .w(width * share)
        .when(share < 1., Styled::overflow_hidden)
        .child(panel)
        .into_any_element()
}

/// One panel's movement. The view that owns it draws again each frame while it moves, and not
/// after.
#[derive(Default)]
pub struct Slide<K> {
    /// The page or thread it belongs to: another one shows its own panel at once.
    scope: Option<K>,
    open: bool,
    from: f32,
    started: Option<Instant>,
}

impl<K: PartialEq> Slide<K> {
    /// The share of the panel that shows, from 0 to 1.
    pub fn at(&mut self, open: bool, scope: K, window: &mut Window, cx: &mut App) -> f32 {
        let duration = panel_duration(cx);
        let now = Instant::now();
        if self.scope.as_ref() != Some(&scope) || duration.is_zero() {
            self.scope = Some(scope);
            self.open = open;
            self.started = None;
        } else if self.open != open {
            self.from = self.share(now, duration);
            self.open = open;
            self.started = Some(now);
        }
        let share = self.share(now, duration);
        if self.started.is_some() {
            window.request_animation_frame();
        }
        share
    }

    pub fn is_moving(&self) -> bool {
        self.started.is_some()
    }

    /// A movement turned round halfway takes as long as the way back is.
    fn share(&mut self, now: Instant, duration: Duration) -> f32 {
        let to = f32::from(u8::from(self.open));
        let Some(started) = self.started else {
            return to;
        };
        let way = (to - self.from).abs();
        let time = duration.as_secs_f32() * way;
        let progress = now.duration_since(started).as_secs_f32() / time.max(f32::EPSILON);
        if progress >= 1. {
            self.started = None;
            return to;
        }
        let eased = cubic_bezier(0., 0., 0.2, 1.)(progress);
        self.from + (to - self.from) * eased
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reversed_movement_starts_where_it_was() {
        let duration = Duration::from_millis(200);
        let start = Instant::now();
        let mut slide = Slide {
            scope: Some(()),
            open: true,
            from: 0.,
            started: Some(start),
        };
        let half = slide.share(start + Duration::from_millis(60), duration);
        assert!(half > 0.5 && half < 1.);
        slide.from = half;
        slide.open = false;
        slide.started = Some(start);
        assert!((slide.share(start, duration) - half).abs() < 0.01);
        assert!(slide.share(start + Duration::from_millis(199), duration) < f32::EPSILON);
        assert!(!slide.is_moving());
    }
}
