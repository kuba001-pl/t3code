//! The light that passes over what a run is doing (`live-tool-shine` and `ActivityShimmerOverlay`
//! of the web app). It moves in thirty steps over 2.2 seconds, and only while the line is drawn:
//! each step asks for one more frame of the views that drew it since the last one.

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use gpui_kit::{
    App, EntityId, Global, HighlightStyle, Hsla, SharedString, StyledText, TextRun, Window,
};

use crate::prefs::{scaled, ui_font};

const TURN: Duration = Duration::from_millis(2_200);
const STEPS: u32 = 30;
/// `4.5rem`.
const WIDTH: f32 = 72.;
/// A label is cut off at the width of the chat, so the rest of a long one needs no light.
const MOST_WIDE: f32 = 740.;
const MOST_LETTERS: usize = 240;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// Over a tool call's label.
    Tool,
    /// Over a whole line with its icon, like "Thinking".
    Line,
}

/// The views that drew a light since its last step.
#[derive(Default)]
struct Drawn {
    views: HashSet<EntityId>,
    runs: bool,
}

impl Global for Drawn {}

/// Where the light is over something `width` wide.
#[derive(Clone, Copy)]
pub struct Light {
    left: f32,
    kind: Kind,
}

/// The light, unless motion is off. Asks for its next step.
pub fn light(kind: Kind, width: f32, window: &Window, cx: &mut App) -> Option<Light> {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    if cx.reduce_motion() {
        return None;
    }
    let view = window.current_view();
    let drawn = cx.default_global::<Drawn>();
    drawn.views.insert(view);
    if !drawn.runs {
        drawn.runs = true;
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(TURN / STEPS).await;
                let goes_on = cx.update(|cx| {
                    let drawn = cx.default_global::<Drawn>();
                    let views = std::mem::take(&mut drawn.views);
                    drawn.runs = !views.is_empty();
                    for view in &views {
                        cx.notify(*view);
                    }
                    !views.is_empty()
                });
                if !goes_on {
                    break;
                }
            }
        })
        .detach();
    }
    let turn = START.elapsed().as_millis() % TURN.as_millis();
    let step = (turn * u128::from(STEPS) / TURN.as_millis()) as f32 / STEPS as f32;
    let band = scaled(WIDTH);
    let way = match kind {
        Kind::Tool => width + band,
        Kind::Line => width + 2. * band,
    };
    Some(Light {
        left: step * way - band,
        kind,
    })
}

impl Light {
    /// How much of the light falls on `x`.
    pub fn at(self, x: f32) -> f32 {
        let band = scaled(WIDTH);
        let from_middle = ((x - self.left) / band - 0.5).abs() * 2.;
        if from_middle >= 1. {
            return 0.;
        }
        let near = 1. - from_middle;
        match self.kind {
            Kind::Tool => near,
            // The stops of `live-activity-focus`'s mask.
            Kind::Line => {
                let stops = [(0., 0.), (0.3, 0.12), (0.7, 0.55), (1., 1.)];
                let after = stops.iter().position(|&(at, _)| at >= near).unwrap_or(3);
                let ((a, low), (b, high)) = (stops[after.max(1) - 1], stops[after.max(1)]);
                low + (high - low) * (near - a) / (b - a)
            }
        }
    }

    pub fn ink(self, x: f32, base: Hsla, lit: Hsla) -> Hsla {
        crate::theme::mix(lit, base, self.at(x))
    }
}

/// A 14px label in `base` with the light on it in `lit`; `lead` is what comes before it in its
/// line.
pub fn label(
    text: impl Into<SharedString>,
    (kind, lead): (Kind, f32),
    base: Hsla,
    lit: Hsla,
    window: &Window,
    cx: &mut App,
) -> (StyledText, Option<Light>) {
    let text = text.into();
    let line: SharedString = if text.contains('\n') {
        text.replace('\n', " ").into()
    } else {
        text
    };
    let run = TextRun {
        len: line.len(),
        font: crate::prefs::font(ui_font()),
        color: base,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let size = crate::prefs::dp(14.);
    let shaped = window
        .text_system()
        .shape_line(line.clone(), size, &[run], None);
    let lead = scaled(lead);
    let width = f32::from(shaped.width()).min(scaled(MOST_WIDE));
    let Some(light) = light(kind, lead + width, window, cx) else {
        return (StyledText::new(line), None);
    };
    let mut highlights = Vec::new();
    let mut start = f32::from(shaped.x_for_index(0));
    for (at, letter) in line.char_indices().take(MOST_LETTERS) {
        let next = at + letter.len_utf8();
        let end = f32::from(shaped.x_for_index(next));
        let middle = lead + f32::midpoint(start, end);
        if light.at(middle) > 0. {
            let style = HighlightStyle {
                color: Some(light.ink(middle, base, lit)),
                ..HighlightStyle::default()
            };
            highlights.push((at..next, style));
        }
        start = end;
    }
    (
        StyledText::new(line).with_highlights(highlights),
        Some(light),
    )
}
