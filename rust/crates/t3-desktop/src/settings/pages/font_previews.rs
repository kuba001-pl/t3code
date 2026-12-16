//! `SettingsFontPreviews`: the prompt, diff and terminal samples under the Typography rows.
//! The web's are a live composer, a Pierre diff and a Ghostty surface; these draw the same
//! fixed content with this client's fonts, palette and terminal painter.

use std::sync::LazyLock;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Bounds, FontWeight, Hsla, IntoElement, ParentElement, Pixels, Styled, canvas, div,
    px, rgb,
};
use serde_json::Value;

use crate::assets::{MONO_FONT, UI_FONT};
use crate::terminal::emulator::{Emulator, GridSize};
use crate::terminal::paint;
use crate::theme::Theme;

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

/// `PromptFontPreview`: `PROMPT_PREVIEW_TEXT` with its skill and file chips.
pub fn prompt(theme: &Theme, family: &str, size: f32) -> AnyElement {
    let dark = theme.is_dark();
    let family = if family.trim().is_empty() {
        UI_FONT.to_owned()
    } else {
        family.trim().to_owned()
    };
    let words = |text: &'static str| {
        text.split(' ')
            .filter(|word| !word.is_empty())
            .map(|word| div().child(word).into_any_element())
            .collect::<Vec<_>>()
    };
    let chip = |glyph: &'static str, glyph_color: u32, ink: u32, label: &'static str| {
        div()
            .flex()
            .items_center()
            .gap(px(size * 0.2))
            .font_weight(FontWeight::MEDIUM)
            .text_color(hex(ink))
            .child(crate::ui::icon(glyph, px(size), hex(glyph_color)))
            .child(label)
            .into_any_element()
    };
    let (skill, file, test_icon, react_icon) = if dark {
        (0xbf_6e_cc, 0x0d_9a_b4, 0xff_67_62, 0x65_c7_eb)
    } else {
        (0x92_43_9f, 0x00_6d_80, 0xd5_2c_36, 0x22_a3_c8)
    };
    let mut parts = words("Use");
    parts.push(chip("box", skill, skill, "frontend-design"));
    parts.extend(words("to fix the flaky test in"));
    parts.push(chip(
        "pierre-typescript",
        test_icon,
        file,
        "surface.test.ts",
    ));
    parts.extend(words("and align the header with"));
    parts.push(chip("pierre-react", react_icon, file, "SettingsPanels.tsx"));
    parts.extend(words("before shipping."));
    div()
        .mt_1()
        .mb_2()
        .px_3()
        .py_2()
        .rounded(px(8.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(px(size * 0.28))
                .font_family(family)
                .text_size(px(size))
                .line_height(px((size * 1.625).round()))
                .text_color(theme.foreground)
                .children(parts),
        )
        .into_any_element()
}

/// The code palette (`assets/themes`: pierre-dark, t3-light) by syntax scope.
static SYNTAX: LazyLock<[Value; 2]> = LazyLock::new(|| {
    [
        serde_json::from_str(include_str!("../../../assets/themes/t3-light.json"))
            .unwrap_or_default(),
        serde_json::from_str(include_str!("../../../assets/themes/t3-dark.json"))
            .unwrap_or_default(),
    ]
});

fn syntax(dark: bool, scope: &str) -> Option<Hsla> {
    let value = SYNTAX[usize::from(dark)]["style"]["syntax"][scope]["color"].as_str()?;
    let rgb = u32::from_str_radix(value.trim_start_matches('#').get(..6)?, 16).ok()?;
    Some(hex(rgb))
}

/// `DIFF_PREVIEW_PATCH`'s lines as `(scope, text)` tokens; `param` is the code foreground's
/// muted tone and `mark` starts the changed span the word diff tints.
const LINES: [(Change, &[(&str, &str)]); 4] = [
    (
        Change::Context(1),
        &[
            ("keyword", "export"),
            ("", " "),
            ("keyword", "function"),
            ("", " "),
            ("function", "formatUser"),
            ("punctuation", "("),
            ("param", "user"),
            ("keyword", ":"),
            ("", " "),
            ("type", "User"),
            ("punctuation", ")"),
            ("", " "),
            ("punctuation", "{"),
        ],
    ),
    (
        Change::Removed(2),
        &[
            ("", "  "),
            ("keyword", "return"),
            ("", " "),
            ("variable", "user"),
            ("punctuation", "."),
            ("variable", "name"),
            ("punctuation", "."),
            ("mark", ""),
            ("function", "toUpperCase"),
            ("punctuation", "();"),
        ],
    ),
    (
        Change::Added(2),
        &[
            ("", "  "),
            ("keyword", "return"),
            ("", " "),
            ("mark", ""),
            ("string", "`"),
            ("keyword", "${"),
            ("variable", "user"),
            ("punctuation", "."),
            ("variable", "name"),
            ("keyword", "}"),
            ("string", " <"),
            ("keyword", "${"),
            ("variable", "user"),
            ("punctuation", "."),
            ("variable", "email"),
            ("keyword", "}"),
            ("string", ">`"),
            ("punctuation", ";"),
            ("", " "),
            ("comment", "// 0O 1lI"),
        ],
    ),
    (Change::Context(3), &[("punctuation", "}")]),
];

#[derive(Clone, Copy)]
enum Change {
    Context(u32),
    Removed(u32),
    Added(u32),
}

/// `CodeFontPreview`: the unified diff of `src/formatUser.ts`, header and word-diff tints.
pub fn code(theme: &Theme, family: &str, size: f32) -> AnyElement {
    let dark = theme.is_dark();
    let family = if family.trim().is_empty() {
        MONO_FONT.to_owned()
    } else {
        family.trim().to_owned()
    };
    let pick = |light: u32, dark_value: u32| hex(if dark { dark_value } else { light });
    let surface = pick(0xff_ff_ff, 0x10_10_10);
    let (removed, removed_word, removed_ink) = (
        pick(0xff_e8_e4, 0x3b_1c_1a),
        pick(0xf9_cc_ca, 0x62_1f_21),
        pick(0xd5_2c_36, 0xff_2e_3f),
    );
    let (added, added_word, added_ink) = (
        pick(0xe7_f4_ec, 0x1b_30_25),
        pick(0xc8_e7_d8, 0x16_4d_37),
        pick(0x18_a4_6c, 0x07_c4_80),
    );
    let line_number = pick(0x8a_8a_8b, 0x9c_9c_9c);
    let line_height = px((size * 1.54).round());
    let row = |change: Change, tokens: &[(&str, &str)]| {
        let (number, bg, word_bg, ink, bar) = match change {
            Change::Context(n) => (n, None, None, line_number, None),
            Change::Removed(n) => (
                n,
                Some(removed),
                Some(removed_word),
                removed_ink,
                Some(removed_ink),
            ),
            Change::Added(n) => (n, Some(added), Some(added_word), added_ink, Some(added_ink)),
        };
        let mut code = div().flex().flex_1().min_w_0().pl(px(8.));
        let mut marked = div().flex();
        let mut in_mark = false;
        for (scope, text) in tokens {
            if *scope == "mark" {
                in_mark = true;
                continue;
            }
            let color = match *scope {
                "" => theme.foreground,
                "param" => theme.muted_foreground,
                scope => syntax(dark, scope).unwrap_or(theme.foreground),
            };
            let token = div().text_color(color).child(text.replace(' ', "\u{a0}"));
            if in_mark {
                marked = marked.child(token);
            } else {
                code = code.child(token);
            }
        }
        if in_mark {
            code = code.child(marked.when_some(word_bg, |span, bg| span.bg(bg).rounded(px(2.))));
        }
        div()
            .flex()
            .h(line_height)
            .items_center()
            .when_some(bg, |line, bg| line.bg(bg))
            .child(
                div()
                    .w(px(4.))
                    .h_full()
                    .when_some(bar, |line, bar| line.bg(bar)),
            )
            .child(
                div()
                    .w(px(28.))
                    .pr(px(4.))
                    .flex()
                    .justify_end()
                    .text_color(ink)
                    .child(number.to_string()),
            )
            .child(code)
    };
    div()
        .mt_1()
        .mb_2()
        .bg(surface)
        .font_family(family)
        .text_size(px(size))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .h(px(42.))
                .px(px(16.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .font_family(UI_FONT)
                        .text_color(theme.foreground)
                        .child(crate::ui::icon("diff-change", px(16.), hex(0x00_9f_ff)))
                        .child("src/formatUser.ts"),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(div().text_color(removed_ink).child("-1"))
                        .child(div().text_color(added_ink).child("+1")),
                ),
        )
        .child(
            div().pb(px(4.)).children(
                LINES
                    .iter()
                    .map(|(change, tokens)| row(*change, tokens).into_any_element()),
            ),
        )
        .into_any_element()
}

const TERMINAL_PROMPT: &str = "\x1b[1;32m→\x1b[0m \x1b[1;36mt3code\x1b[0m \x1b[1;34mgit:(\x1b[1;31mmain\x1b[1;34m)\x1b[0m \x1b[1;33m✗\x1b[0m ";

fn transcript() -> String {
    format!(
        "{TERMINAL_PROMPT}vpr dev\r\n\r\n  \x1b[1;32mVITE\x1b[0m \x1b[32mv7.1.1\x1b[0m  \x1b[2mready in\x1b[0m \x1b[1m1.24s\x1b[0m\r\n\r\n  \x1b[32m→\x1b[0m  \x1b[2mLocal:\x1b[0m    \x1b[4;36mhttp://127.0.0.1:5173/\x1b[0m\r\n  \x1b[32m→\x1b[0m  \x1b[2mNetwork:\x1b[0m  \x1b[4;36mhttp://192.168.1.24:5173/\x1b[0m\r\n\r\n  \x1b[32m✓ 85 passed\x1b[0m   \x1b[33m△ 2 warnings\x1b[0m   \x1b[31m✗ 0 failed\x1b[0m\r\n\r\n  \x1b[42;30m READY \x1b[0m \x1b[2mwatching for changes, press\x1b[0m \x1b[1mq\x1b[0m \x1b[2mto quit\x1b[0m\r\n\r\n{TERMINAL_PROMPT}"
    )
}

/// `TERMINAL_PREVIEW_ROWS`: the box fits the whole transcript.
const TERMINAL_ROWS: usize = 12;

/// `TerminalFontPreview`: the transcript painted by the terminal drawer's painter, at its font.
pub fn terminal(theme: &Theme) -> AnyElement {
    let colors = paint::TerminalColors::new(theme);
    div()
        .mt_1()
        .mb_2()
        .rounded(px(8.))
        .border_1()
        .border_color(theme.border)
        .overflow_hidden()
        .child(
            canvas(
                |_, window, _| paint::metrics(window),
                move |bounds: Bounds<Pixels>, metrics, window, cx| {
                    let (cols, _) = paint::fit(bounds, metrics);
                    let mut emulator = Emulator::new(GridSize {
                        cols,
                        rows: TERMINAL_ROWS,
                    });
                    emulator.advance(&transcript());
                    paint::paint(&emulator, bounds, metrics, &colors, false, window, cx);
                },
            )
            .w_full()
            .h(px(18. * TERMINAL_ROWS as f32 + 8.)),
        )
        .into_any_element()
}
