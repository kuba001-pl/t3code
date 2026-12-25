//! PowerPoint files (`presentation.worker.ts`).

use betteroffice_pptx::{PngTarget, Presentation, RenderOptions};

use super::{picture, scale};
use crate::protocol::{Failure, OfficePage, Reply, Request};
use crate::{Answer, Document, Opened};

const EMU_PER_PIXEL: f32 = 9525.;
/// `shadowPixelsPerPixel`: past it a slide is drawn without its shadows.
const SHADOWS: u64 = 16;
const MAX_SLIDES: usize = 500;

struct Slides {
    deck: Presentation,
    size: [f32; 2],
}

pub fn open(bytes: &[u8]) -> Opened {
    let deck = Presentation::open(bytes).map_err(|_| Failure::OfficeInvalid)?;
    let snapshot = deck.snapshot().map_err(|_| Failure::OfficeInvalid)?;
    if snapshot.slides.is_empty() || snapshot.slides.len() > MAX_SLIDES {
        return Err(Failure::PresentationSlideCount);
    }
    let size =
        [snapshot.width_emu, snapshot.height_emu].map(|side| (side as f32 / EMU_PER_PIXEL).max(1.));
    // The snapshot leaves the hidden flags out; the parsed slides have them.
    let hidden = |index: usize| {
        let slide = deck.slides().get(index);
        slide.and_then(|slide| slide.hidden).unwrap_or_default()
    };
    let pages = snapshot.slides.iter().enumerate();
    let pages = pages.map(|(index, slide)| OfficePage {
        size,
        hidden: hidden(index),
        notes: Some(slide.notes.trim().to_owned()).filter(|notes| !notes.is_empty()),
    });
    let reply = Reply::Office {
        slides: true,
        pages: pages.collect(),
    };
    Ok((Box::new(Slides { deck, size }), reply, Vec::new()))
}

impl Document for Slides {
    fn answer(&mut self, request: Request) -> Answer {
        let Request::Page { index, width } = request else {
            return Err(Failure::PreviewFailed);
        };
        let scale = scale(self.size, width);
        let pixels = f64::from(self.size[0] * self.size[1] * scale * scale);
        let target = PngTarget { slide: index };
        let mut options = RenderOptions {
            scale,
            max_shadow_pixels: pixels as u64 * SHADOWS,
            ..RenderOptions::default()
        };
        let drawn = self.deck.render_png(target, &options).or_else(|_| {
            options.max_shadow_pixels = 0;
            self.deck.render_png(target, &options)
        });
        picture(&drawn.map_err(|_| Failure::SlideFailed)?.bytes)
    }
}
