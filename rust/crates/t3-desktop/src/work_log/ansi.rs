//! The colours in a command's output (`terminalOutputSpans` in `packages/shared`).

use std::ops::Range;

use gpui_kit::{Hsla, rgb};

/// The most coloured stretches one output is drawn with.
const MOST: usize = 2_000;

const DARK: [u32; 16] = [
    0x3b_40_48, 0xf4_70_67, 0x57_ab_5a, 0xc6_90_26, 0x53_9b_f5, 0xb0_83_f0, 0x39_c5_cf, 0xad_ba_c7,
    0x76_83_90, 0xff_93_8a, 0x6b_c4_6d, 0xda_aa_3f, 0x6c_b6_ff, 0xdc_bd_fb, 0x56_d4_dd, 0xcd_d9_e5,
];
const LIGHT: [u32; 16] = [
    0x24_29_2f, 0xcf_22_2e, 0x11_63_29, 0x7d_4e_00, 0x05_50_ae, 0x82_50_df, 0x1b_7c_83, 0x6e_77_81,
    0x57_60_6a, 0xa4_0e_26, 0x1a_7f_37, 0x63_3c_01, 0x09_69_da, 0x66_39_ba, 0x31_92_aa, 0x8c_95_9f,
];

/// A stretch of the plain text in its own colours.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub range: Range<usize>,
    pub ink: Option<Hsla>,
    pub background: Option<Hsla>,
}

#[derive(Default, Clone, Copy)]
struct Pen {
    ink: Option<u32>,
    background: Option<u32>,
    dim: bool,
    inverse: bool,
}

fn xterm(index: u32, palette: &[u32; 16]) -> u32 {
    let gray = |level: u32| level << 16 | level << 8 | level;
    match index {
        0..16 => palette[index as usize],
        232.. => gray(8 + (index.min(255) - 232) * 10),
        _ => {
            let channel = |value: u32| if value == 0 { 0 } else { 55 + value * 40 };
            let cube = index - 16;
            channel(cube / 36) << 16 | channel(cube / 6 % 6) << 8 | channel(cube % 6)
        }
    }
}

impl Pen {
    /// Takes one sequence's parameters.
    fn apply(&mut self, params: &str, palette: &[u32; 16]) {
        let mut codes = params
            .split(';')
            .map(|code| code.parse::<u32>().unwrap_or(0));
        while let Some(code) = codes.next() {
            let mut extended = || match codes.next() {
                Some(5) => codes.next().map(|index| xterm(index, palette)),
                Some(2) => {
                    let mut channel = || codes.next().map(|value| value.min(255));
                    Some(channel()? << 16 | channel()? << 8 | channel()?)
                }
                _ => None,
            };
            match code {
                0 => *self = Self::default(),
                2 => self.dim = true,
                7 => self.inverse = true,
                22 => self.dim = false,
                27 => self.inverse = false,
                30..=37 => self.ink = Some(palette[code as usize - 30]),
                90..=97 => self.ink = Some(palette[code as usize - 82]),
                40..=47 => self.background = Some(palette[code as usize - 40]),
                100..=107 => self.background = Some(palette[code as usize - 92]),
                38 => self.ink = extended(),
                48 => self.background = extended(),
                39 => self.ink = None,
                49 => self.background = None,
                _ => {}
            }
        }
    }

    fn colors(self, palette: &[u32; 16], muted: Hsla) -> (Option<Hsla>, Option<Hsla>) {
        let (mut ink, mut background) = (self.ink, self.background);
        if self.inverse {
            (ink, background) = (background, Some(ink.unwrap_or(palette[7])));
        }
        // Badges like "PASS" on green assume a terminal's own palette; keep their text readable.
        if let Some(under) = background
            && ink.is_none_or(|ink| contrast(ink, under) < 3.)
        {
            ink = Some(if luminance(under) > 0.3 {
                0x1f_23_28
            } else {
                0xff_ff_ff
            });
        }
        let ink = match (ink, self.dim) {
            (ink, false) => ink.map(|ink| rgb(ink).into()),
            (Some(ink), true) => Some(Hsla::from(rgb(ink)).opacity(0.65)),
            (None, true) => Some(muted.opacity(0.65)),
        };
        (ink, background.map(|color| rgb(color).into()))
    }
}

fn luminance(color: u32) -> f32 {
    let channel = |shift: u32| {
        let scaled = (color >> shift & 0xff) as f32 / 255.;
        if scaled <= 0.03928 {
            scaled / 12.92
        } else {
            ((scaled + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

fn contrast(a: u32, b: u32) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `text` without its colour codes, and where the coloured stretches are in it.
pub fn spans(text: &str, dark: bool, muted: Hsla) -> (String, Vec<Span>) {
    let palette = if dark { &DARK } else { &LIGHT };
    let mut plain = String::with_capacity(text.len());
    let mut spans = Vec::new();
    let mut pen = Pen::default();
    let mut rest = text;
    while !rest.is_empty() {
        let at = rest.find("\u{1b}[").unwrap_or(rest.len());
        let start = plain.len();
        plain.push_str(&rest[..at]);
        let (ink, background) = pen.colors(palette, muted);
        if at > 0 && (ink.is_some() || background.is_some()) && spans.len() < MOST {
            spans.push(Span {
                range: start..plain.len(),
                ink,
                background,
            });
        }
        let Some(code) = rest.get(at + 2..) else {
            break;
        };
        let end = code
            .find(|c: char| ('@'..='~').contains(&c))
            .unwrap_or(code.len());
        if code[end..].starts_with('m') {
            pen.apply(&code[..end], palette);
        }
        rest = code.get(end + 1..).unwrap_or("");
    }
    (plain, spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_leave_the_text_and_mark_where_they_were() {
        let muted = rgb(0x80_80_80).into();
        let (plain, found) = spans(
            "ok \u{1b}[0;32mgreen\u{1b}[0m \u{1b}[38;5;196mred\u{1b}[39m é\u{1b}[42mPASS\u{1b}[0m",
            true,
            muted,
        );
        assert_eq!(plain, "ok green red éPASS");
        let words: Vec<&str> = found
            .iter()
            .map(|span| &plain[span.range.clone()])
            .collect();
        assert_eq!(words, ["green", "red", "PASS"]);
        assert_eq!(found[1].ink, Some(rgb(0xff_00_00).into()));
        assert_eq!(found[2].ink, Some(rgb(0x1f_23_28).into()));
    }
}
