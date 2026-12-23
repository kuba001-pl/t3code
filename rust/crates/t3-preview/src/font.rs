//! Font files (`FontViewer.tsx`): a sample of the letters at several sizes.

use std::fmt::Write;

use harfrust::{ShapeOptions, ShaperData, UnicodeBuffer};
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, GlyphId, MetadataProvider};

use crate::protocol::{Failure, Reply, Request};
use crate::{Answer, Document, Opened, svg};

const MAX_BYTES: usize = 10 * 1024 * 1024;
const PADDING: f32 = 32.;
const LETTERS: [&str; 3] = [
    "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
    "abcdefghijklmnopqrstuvwxyz",
    "0123456789 !?&@#%(){}[]",
];
const SENTENCE: &str = "The quick brown fox jumps over the lazy dog.";

struct Sample {
    bytes: Vec<u8>,
    /// The system's fonts, for the size labels.
    fonts: Option<std::sync::Arc<resvg::usvg::fontdb::Database>>,
}

pub fn open(bytes: &[u8]) -> Opened {
    if bytes.len() > MAX_BYTES {
        return Err(Failure::FontTooLarge);
    }
    let damaged = |_| Failure::FontDamaged;
    let bytes = match bytes.get(..4) {
        Some(b"wOFF") => wuff::decompress_woff1(bytes).map_err(damaged)?,
        Some(b"wOF2") => wuff::decompress_woff2(bytes).map_err(damaged)?,
        _ => bytes.to_vec(),
    };
    let font = FontRef::from_index(&bytes, 0).map_err(|_| Failure::FontDamaged)?;
    if font.outline_glyphs().get(GlyphId::new(0)).is_none() {
        return Err(Failure::FontDamaged);
    }
    Ok((
        Box::new(Sample { bytes, fonts: None }),
        Reply::Ready,
        Vec::new(),
    ))
}

impl Document for Sample {
    fn answer(&mut self, request: Request) -> Answer {
        let Request::Sample {
            width,
            scale,
            color,
        } = request
        else {
            return Err(Failure::PreviewFailed);
        };
        if color.len() != 6 || !color.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Failure::PreviewFailed);
        }
        let font = FontRef::from_index(&self.bytes, 0).map_err(|_| Failure::FontDamaged)?;
        let mut page = Page::new(&font, width.clamp(80., 4000.));
        page.paragraph(40., 40. * 0.67, None, &["Font preview"], None);
        page.paragraph(24., 24., None, &LETTERS, Some(1.4));
        for size in [12., 16., 24., 40., 64.] {
            let label = format!("{size} px");
            page.paragraph(size, size, Some(&label), &[SENTENCE], Some(1.4));
        }
        let svg = page.finish(&color);
        let fonts = self.fonts.get_or_insert_with(|| svg::fonts(&[], true));
        let tree = svg::parse(svg.as_bytes(), fonts.clone())?;
        svg::paint(&tree, (tree.size().width() * scale) as u32)
    }
}

/// Text set the way a browser sets it, drawn as outlines.
struct Page<'a> {
    font: &'a FontRef<'a>,
    data: ShaperData,
    width: f32,
    top: f32,
    margin: f32,
    path: String,
    labels: String,
}

impl<'a> Page<'a> {
    fn new(font: &'a FontRef<'a>, width: f32) -> Self {
        Self {
            data: ShaperData::new(font),
            font,
            width,
            top: PADDING,
            margin: 0.,
            path: String::new(),
            labels: String::new(),
        }
    }

    fn paragraph(
        &mut self,
        size: f32,
        margin: f32,
        label: Option<&str>,
        lines: &[&str],
        line_height: Option<f32>,
    ) {
        self.top += self.margin.max(margin);
        self.margin = margin;
        if let Some(label) = label {
            let baseline = self.top + 12.8;
            let _ = write!(
                self.labels,
                "<text x=\"{PADDING}\" y=\"{baseline}\">{label}</text>"
            );
            self.top += 16. + 8.;
        }
        let metrics = self.font.metrics(Size::new(size), LocationRef::default());
        let (ascent, descent) = (metrics.ascent, -metrics.descent);
        let height = line_height.map_or(ascent + descent + metrics.leading, |lines| lines * size);
        let lines: Vec<String> = lines
            .iter()
            .flat_map(|line| self.wrap(line, size))
            .collect();
        for line in lines {
            let baseline = self.top + (height - ascent - descent) / 2. + ascent;
            self.line(&line, size, baseline);
            self.top += height;
        }
    }

    fn shape(&self, text: &str) -> (Vec<(GlyphId, f32, f32, f32)>, f32) {
        let shaper = self.data.shaper(self.font).build();
        let units = shaper.units_per_em().max(1) as f32;
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        let shaped = shaper.shape(buffer, ShapeOptions::new());
        let mut x = 0.;
        let glyphs = shaped
            .glyph_infos()
            .iter()
            .zip(shaped.glyph_positions())
            .map(|(info, position)| {
                let at = x + position.x_offset as f32 / units;
                let advance = position.x_advance as f32 / units;
                x += advance;
                let lift = position.y_offset as f32 / units;
                (GlyphId::new(info.glyph_id), at, lift, advance)
            })
            .collect();
        (glyphs, x)
    }

    /// Lines that fit, broken between words and, in a longer word, anywhere.
    fn wrap(&self, text: &str, size: f32) -> Vec<String> {
        let room = (self.width - 2. * PADDING) / size;
        let fits = |text: &str| self.shape(text).1 <= room;
        let mut lines = Vec::new();
        let mut line = String::new();
        for word in text.split_inclusive(' ') {
            if !fits(&format!("{line}{}", word.trim_end())) && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            line.push_str(word);
            while !fits(line.trim_end()) && line.trim_end().chars().count() > 1 {
                let cut = (1..line.len())
                    .rev()
                    .find(|cut| line.is_char_boundary(*cut) && fits(&line[..*cut]))
                    .unwrap_or_else(|| line.chars().next().map_or(1, char::len_utf8));
                let rest = line.split_off(cut);
                lines.push(std::mem::replace(&mut line, rest));
            }
        }
        lines.push(line);
        lines
    }

    fn line(&mut self, text: &str, size: f32, baseline: f32) {
        let outlines = self.font.outline_glyphs();
        for (glyph, x, lift, _) in self.shape(text).0 {
            let Some(outline) = outlines.get(glyph) else {
                continue;
            };
            let mut pen = Pen {
                path: &mut self.path,
                x: PADDING + x * size,
                y: baseline - lift * size,
            };
            let settings = DrawSettings::unhinted(Size::new(size), LocationRef::default());
            // A glyph with a broken outline is left out, as a browser does.
            let _ = outline.draw(settings, &mut pen);
        }
    }

    fn finish(self, color: &str) -> String {
        let (width, height) = (self.width, self.top + self.margin + PADDING);
        format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" \
             fill=\"#{color}\"><path d=\"{}\"/><g font-family=\"monospace\" font-size=\"12\" \
             opacity=\"0.6\">{}</g></svg>",
            self.path, self.labels
        )
    }
}

struct Pen<'a> {
    path: &'a mut String,
    x: f32,
    y: f32,
}

impl Pen<'_> {
    fn points(&mut self, command: char, points: &[(f32, f32)]) {
        self.path.push(command);
        for (x, y) in points {
            let _ = write!(self.path, "{:.2} {:.2} ", self.x + x, self.y - y);
        }
    }
}

impl OutlinePen for Pen<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.points('M', &[(x, y)]);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.points('L', &[(x, y)]);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.points('Q', &[(cx0, cy0), (x, y)]);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.points('C', &[(cx0, cy0), (cx1, cy1), (x, y)]);
    }

    fn close(&mut self) {
        self.path.push('Z');
    }
}
