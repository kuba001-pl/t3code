//! TeX formulas in chat markdown. RaTeX lays them out with KaTeX's metrics, as the web's renderer
//! does, and the glyphs are drawn from KaTeX's own fonts in the colour of the text around them.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Once;

use gpui_kit::component::text::{
    InlineElement, InlineRenderContext, MarkdownExtensions, MarkdownNode, MarkdownParseContext,
    MarkdownPlugin, markdown_ast,
};
use gpui_kit::{
    AnyElement, App, Bounds, FontStyle, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, PathBuilder, Pixels, SharedString, StatefulInteractiveElement, Styled, TextRun,
    Window, canvas, div, fill, point, px, size,
};
use ratex_layout::{LayoutOptions, layout, to_display_list};
use ratex_types::display_item::{DisplayItem, DisplayList};
use ratex_types::math_style::MathStyle;
use ratex_types::path_command::PathCommand;

use crate::ui::theme;

const INLINE: &str = "t3-formula";
const BLOCK: &str = "t3-formula-block";
/// `[data-markdown-math] > svg { font-size: 1.21em }`.
const SCALE: f32 = 1.21;
/// The engine recurses over the source, so an endless nest would run out of stack.
const MAX_LENGTH: usize = 4_000;
const MAX_DEPTH: usize = 60;
const KEPT: usize = 256;

struct Formula {
    tex: String,
    display: bool,
}

/// Both parsers and renderers of formulas, for the chat's markdown.
pub fn extend(extensions: MarkdownExtensions) -> MarkdownExtensions {
    extensions
        .block_parser(|node, _| {
            let tex = match node {
                markdown_ast::Node::Math(math) => &math.value,
                markdown_ast::Node::Code(code) if code.lang.as_deref() == Some("math") => {
                    let position = code.position.as_ref()?;
                    let closed =
                        position.end.line > position.start.line + code.value.lines().count();
                    closed.then_some(())?;
                    &code.value
                }
                _ => return None,
            };
            let tex = tex.trim().to_owned();
            let text = tex.clone();
            typeset(&tex, true)?;
            Some(
                MarkdownNode::new(BLOCK, Formula { tex, display: true })
                    .markdown(format!("\\[\n{text}\n\\]\n\n"))
                    .text(text),
            )
        })
        .block_renderer(BLOCK, |node, window, _| {
            let style = window.text_style();
            let size = style.font_size.to_pixels(window.rem_size());
            let ink = style.color;
            match node
                .data::<Formula>()
                .and_then(|formula| draw(formula, size, ink))
            {
                Some((formula, _)) => scrolled(formula),
                None => div().child(node.as_text().to_owned()).into_any_element(),
            }
        })
        .plugin(Formulas)
}

struct Formulas;

impl MarkdownPlugin for Formulas {
    fn name(&self) -> &str {
        INLINE
    }

    fn parse(
        &self,
        node: &markdown_ast::Node,
        cx: &MarkdownParseContext<'_>,
    ) -> Option<MarkdownNode> {
        let markdown_ast::Node::InlineMath(math) = node else {
            return None;
        };
        let source = cx.node_source(node)?;
        let display = source.starts_with("$$");
        // `$5 and $10`: a space before the closing dollar leaves both as prose.
        if !display && source[..source.len() - 1].ends_with(' ') {
            return None;
        }
        let tex = math.value.trim().to_owned();
        typeset(&tex, display)?;
        let text = tex.clone();
        Some(
            MarkdownNode::new(INLINE, Formula { tex, display })
                .markdown(format!("\\({text}\\)"))
                .text(text),
        )
    }

    fn render(&self, node: &MarkdownNode, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let ink = theme(cx).foreground;
        node.data::<Formula>()
            .and_then(|formula| draw(formula, px(14.), ink))
            .map_or_else(|| div().into_any_element(), |(formula, _)| formula)
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        _: &mut Window,
        _: &mut App,
    ) -> Option<InlineElement> {
        let ink = context.text_style().color;
        let (formula, baseline) = draw(node.data()?, context.font_size(), ink)?;
        Some(InlineElement::new(formula).with_baseline(baseline))
    }
}

/// A formula wider than its block scrolls, with room for the glyphs that reach past its box.
fn scrolled(formula: AnyElement) -> AnyElement {
    div()
        .id("formula")
        .w_full()
        .px_0p5()
        .py(px(3.))
        .overflow_x_scroll()
        .child(formula)
        .into_any_element()
}

/// The formula's box and its baseline from the top.
fn draw(formula: &Formula, font_size: Pixels, ink: Hsla) -> Option<(AnyElement, Pixels)> {
    let list = typeset(&formula.tex, formula.display)?;
    let em = font_size * SCALE;
    let length = |value: f64| em * value as f32;
    let (width, height) = (length(list.width), length(list.total_height()));
    let baseline = length(list.height);
    let drawing = canvas(
        |_, _, cx| load_fonts(cx),
        move |bounds, (), window, cx| paint(&list, bounds, em, ink, window, cx),
    )
    .flex_none()
    .w(width)
    .h(height);
    Some((drawing.into_any_element(), baseline))
}

fn load_fonts(cx: &mut App) {
    static LOADED: Once = Once::new();
    LOADED.call_once(|| {
        let faces = FACES.iter().map(|bytes| Cow::Borrowed(*bytes)).collect();
        if let Err(error) = cx.text_system().add_fonts(faces) {
            eprintln!("could not load the formula fonts: {error}");
        }
    });
}

macro_rules! faces {
    ($($name:literal),* $(,)?) => {
        /// KaTeX's fonts (SIL Open Font License 1.1, `assets/fonts/katex/OFL.txt`).
        static FACES: &[&[u8]] = &[$(include_bytes!(concat!("../assets/fonts/katex/KaTeX_", $name, ".ttf"))),*];
    };
}
faces![
    "AMS-Regular",
    "Caligraphic-Bold",
    "Caligraphic-Regular",
    "Fraktur-Bold",
    "Fraktur-Regular",
    "Main-Bold",
    "Main-BoldItalic",
    "Main-Italic",
    "Main-Regular",
    "Math-BoldItalic",
    "Math-Italic",
    "SansSerif-Bold",
    "SansSerif-Italic",
    "SansSerif-Regular",
    "Script-Regular",
    "Size1-Regular",
    "Size2-Regular",
    "Size3-Regular",
    "Size4-Regular",
    "Typewriter-Regular",
];

/// `Main-BoldItalic` as a font of the text system.
fn face(name: &str) -> gpui_kit::Font {
    let (family, cut) = name.split_once('-').unwrap_or((name, "Regular"));
    let mut font = match family {
        "CJK" | "Emoji" => gpui_kit::font(crate::prefs::ui_font()),
        family => gpui_kit::font(SharedString::from(format!("KaTeX_{family}"))),
    };
    if cut.contains("Bold") {
        font.weight = FontWeight::BOLD;
    }
    if cut.contains("Italic") {
        font.style = FontStyle::Italic;
    }
    font
}

fn paint(
    list: &DisplayList,
    bounds: Bounds<Pixels>,
    em: Pixels,
    ink: Hsla,
    window: &mut Window,
    cx: &mut App,
) {
    let at = |x: f64, y: f64| bounds.origin + point(em * x as f32, em * y as f32);
    let color = |color: &ratex_types::color::Color| {
        if (color.r, color.g, color.b) == (0., 0., 0.) {
            return ink;
        }
        gpui_kit::Rgba {
            r: color.r,
            g: color.g,
            b: color.b,
            a: color.a * ink.a,
        }
        .into()
    };
    for item in &list.items {
        match item {
            DisplayItem::GlyphPath {
                x,
                y,
                scale,
                font,
                char_code,
                color: tint,
            } => {
                let Some(letter) = char::from_u32(*char_code) else {
                    continue;
                };
                let text = SharedString::from(String::from(letter));
                let run = TextRun {
                    len: text.len(),
                    font: face(font),
                    color: color(tint),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let glyph = window
                    .text_system()
                    .shape_line(text, em * *scale as f32, &[run], None);
                let origin = at(*x, *y) - point(px(0.), glyph.ascent);
                let line = glyph.ascent + glyph.descent;
                let _ = glyph.paint(origin, line, gpui_kit::TextAlign::Left, None, window, cx);
            }
            DisplayItem::Line {
                x,
                y,
                width,
                thickness,
                color: tint,
                ..
            } => {
                let thick = (em * *thickness as f32).max(px(1.) / window.scale_factor());
                let line = Bounds::new(
                    at(*x, *y) - point(px(0.), thick / 2.),
                    size(em * *width as f32, thick),
                );
                window.paint_quad(fill(line, color(tint)));
            }
            DisplayItem::Rect {
                x,
                y,
                width,
                height,
                color: tint,
            } => {
                let area = size(em * *width as f32, em * *height as f32);
                window.paint_quad(fill(Bounds::new(at(*x, *y), area), color(tint)));
            }
            DisplayItem::Path {
                x,
                y,
                commands,
                fill,
                color: tint,
            } => {
                let mut path = if *fill {
                    PathBuilder::fill()
                } else {
                    PathBuilder::stroke(em * 0.04)
                };
                let to = |px: f64, py: f64| at(x + px, y + py);
                for command in commands {
                    match *command {
                        PathCommand::MoveTo { x, y } => path.move_to(to(x, y)),
                        PathCommand::LineTo { x, y } => path.line_to(to(x, y)),
                        PathCommand::CubicTo {
                            x1,
                            y1,
                            x2,
                            y2,
                            x,
                            y,
                        } => path.cubic_bezier_to(to(x, y), to(x1, y1), to(x2, y2)),
                        PathCommand::QuadTo { x1, y1, x, y } => {
                            path.curve_to(to(x, y), to(x1, y1));
                        }
                        PathCommand::Close => path.close(),
                    }
                }
                if let Ok(path) = path.build() {
                    window.paint_path(path, color(tint));
                }
            }
        }
    }
}

/// The formula laid out in ems; `None` for one the engine refuses, which stays as written.
fn typeset(tex: &str, display: bool) -> Option<Rc<DisplayList>> {
    type Kept = HashMap<(String, bool), Option<Rc<DisplayList>>>;
    thread_local! {
        static KNOWN: RefCell<Kept> = RefCell::default();
    }
    let key = (tex.to_owned(), display);
    if let Some(known) = KNOWN.with_borrow(|known| known.get(&key).cloned()) {
        return known;
    }
    let list = lay_out(tex, display).map(Rc::new);
    KNOWN.with_borrow_mut(|known| {
        if known.len() >= KEPT {
            known.clear();
        }
        known.insert(key, list.clone());
    });
    list
}

fn lay_out(tex: &str, display: bool) -> Option<DisplayList> {
    if tex.is_empty() || tex.len() > MAX_LENGTH || depth(tex) > MAX_DEPTH {
        return None;
    }
    std::panic::catch_unwind(|| {
        let nodes = ratex_parser::parse(tex).ok()?;
        let style = if display {
            MathStyle::Display
        } else {
            MathStyle::Text
        };
        let options = LayoutOptions {
            style,
            ..LayoutOptions::default()
        };
        Some(to_display_list(&layout(&nodes, &options)))
    })
    .ok()
    .flatten()
}

/// How deep the source can nest: open groups, and commands that take what follows them.
fn depth(tex: &str) -> usize {
    let (mut open, mut run, mut deepest) = (0usize, 0usize, 0usize);
    let mut letters = tex.chars().peekable();
    while let Some(letter) = letters.next() {
        match letter {
            '{' | '[' => (open, run) = (open + 1, 0),
            '}' | ']' => (open, run) = (open.saturating_sub(1), 0),
            '\\' => {
                let mut name = String::new();
                while let Some(next) = letters.next_if(char::is_ascii_alphabetic) {
                    name.push(next);
                }
                if name.is_empty() {
                    letters.next();
                }
                match name.as_str() {
                    "left" | "begin" => open += 1,
                    "right" | "end" => open = open.saturating_sub(1),
                    _ => run += 1,
                }
            }
            _ if letter.is_whitespace() => {}
            _ => run = 0,
        }
        deepest = deepest.max(open + run);
    }
    deepest
}

/// `source` with `\(…\)`, `\[…\]` and a line's own `$$…$$` written in the dollar forms the
/// markdown parser reads, outside code.
pub fn prepare(source: &str) -> Cow<'_, str> {
    if !crate::prefs::math()
        || !["\\(", "\\[", "$$"]
            .iter()
            .any(|mark| source.contains(mark))
    {
        return Cow::Borrowed(source);
    }
    let mut out = String::with_capacity(source.len() + 16);
    let mut rest = source;
    let mut fence: Option<(char, usize)> = None;
    while !rest.is_empty() {
        let end = rest.find('\n').map_or(rest.len(), |at| at + 1);
        let line = &rest[..end];
        let trimmed = line.trim_start();
        let mark = trimmed
            .chars()
            .next()
            .filter(|mark| matches!(mark, '`' | '~'));
        let length = mark.map_or(0, |mark| trimmed.chars().take_while(|c| *c == mark).count());
        match (fence, mark) {
            (Some((open, least)), Some(mark))
                if mark == open && length >= least && trimmed[length..].trim().is_empty() =>
            {
                fence = None;
            }
            (None, Some(mark)) if length >= 3 => fence = Some((mark, length)),
            (None, _) => {
                rest = prose(rest, end, &mut out);
                continue;
            }
            _ => {}
        }
        out.push_str(line);
        rest = &rest[end..];
    }
    Cow::Owned(out)
}

/// Writes the line `rest[..end]`, and the formula it opens when that runs on past its end.
fn prose<'s>(rest: &'s str, end: usize, out: &mut String) -> &'s str {
    let line = &rest[..end];
    let indent = &line[..line.len() - line.trim_start().len()];
    let opened = line.trim_start();
    for (open, close) in [("\\[", "\\]"), ("$$", "$$")] {
        let Some(body) = opened.strip_prefix(open) else {
            continue;
        };
        let start = end - body.len();
        let Some(length) = rest[start..].find(close) else {
            continue;
        };
        let tex = &rest[start..start + length];
        let after = &rest[start + length + close.len()..];
        let tail = after.find('\n').map_or(after.len(), |at| at + 1);
        // A blank line ends the paragraph, and with it the formula.
        let whole = after[..tail].trim().is_empty() && !tex.contains("\n\n");
        if whole && !tex.trim().is_empty() {
            let tex = tex.trim();
            out.push_str(&format!("{indent}$$\n{indent}{tex}\n{indent}$$\n"));
            return &after[tail..];
        }
    }
    let mut at = 0;
    while let Some(letter) = line[at..].chars().next() {
        let here = &line[at..];
        if letter == '`' {
            let ticks = here.len() - here.trim_start_matches('`').len();
            let close = "`".repeat(ticks);
            let span = here[ticks..]
                .find(&close)
                .map_or(ticks, |to| ticks * 2 + to);
            out.push_str(&here[..span]);
            at += span;
            continue;
        }
        let forms = [("\\(", "\\)", "$"), ("\\[", "\\]", "$$")];
        let formula = forms.iter().find_map(|(open, close, dollars)| {
            let body = here.strip_prefix(open)?;
            let length = body.find(close)?;
            let tex = body[..length].trim();
            (!tex.is_empty()).then_some((tex, dollars, open.len() + length + close.len()))
        });
        if let Some((tex, dollars, length)) = formula {
            out.push_str(dollars);
            out.push_str(tex);
            out.push_str(dollars);
            at += length;
        } else if here.starts_with("\\\\") {
            out.push_str("\\\\");
            at += 2;
        } else {
            out.push(letter);
            at += letter.len_utf8();
        }
    }
    &rest[end..]
}

#[cfg(test)]
mod tests {
    use super::{lay_out, prepare};

    #[test]
    fn brackets_become_dollars_outside_code() {
        for (source, prepared) in [
            ("so \\(x^2\\) holds", "so $x^2$ holds"),
            ("\\[ a = b \\]\nnext", "$$\na = b\n$$\nnext"),
            ("\\[\na\n\\]", "$$\na\n$$\n"),
            ("$$a$$\n", "$$\na\n$$\n"),
            ("use `\\(x\\)` here", "use `\\(x\\)` here"),
            ("```\n\\(x\\)\n```\n", "```\n\\(x\\)\n```\n"),
            ("\\(open", "\\(open"),
        ] {
            assert_eq!(prepare(source), prepared, "{source}");
        }
    }

    /// Message text is not trusted: test threads have a quarter of the main thread's stack.
    #[test]
    fn hostile_formulas_are_refused_or_drawn() {
        assert!(lay_out("\\frac{a}{b} + \\sqrt{x}", true).is_some());
        assert!(lay_out("\\frac{a}{", true).is_none());
        for part in [
            "{",
            "\\sqrt",
            "\\sqrt{",
            "\\left(",
            "x^{",
            "\\frac1",
            "\\begin{matrix}",
        ] {
            for count in [59, 400, 4_000] {
                let _ = lay_out(&part.repeat(count), true);
            }
        }
        let _ = lay_out("\\def\\a{\\a\\a}\\a", true);
    }
}
