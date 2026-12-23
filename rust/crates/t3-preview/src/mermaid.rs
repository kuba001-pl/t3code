//! Mermaid diagrams, drawn by the web's own renderer (Pele, `assets/pele.global.js`, MIT): it is
//! one script without dependencies that turns a diagram into SVG, so it runs in a script engine
//! with nothing but a text measurer around it.

use std::collections::HashMap;

use boa_engine::property::Attribute;
use boa_engine::{Context, JsArgs, JsValue, NativeFunction, Source, js_string};
use harfrust::{ShapeOptions, ShaperData, UnicodeBuffer};
use resvg::usvg::fontdb::{Database, Family, Query, Style, Weight};
use serde::Deserialize;
use skrifa::FontRef;

use crate::protocol::{Failure, Reply, Request};
use crate::{Answer, Document, Opened, svg};

const PELE: &[u8] = include_bytes!("../assets/pele.global.js");

/// `mountWith`: a diagram wider than its column is laid out again for that width, when its kind
/// can be; the rest are only scaled down.
const DRAW: &str = r"
(source, width) => {
  const options = { links: false, images: false, autoDirection: false, idPrefix: 'd', measurer: { width: measure } };
  try {
    let drawn = pele.render(source, options);
    if (width > 0 && width < drawn.width && pele.render(source, { ...options, maxWidth: 1 }).svg !== drawn.svg)
      drawn = pele.render(source, { ...options, maxWidth: width });
    return JSON.stringify({ svg: drawn.svg, width: drawn.width, height: drawn.height });
  } catch (error) {
    return JSON.stringify({ error: error instanceof Error ? error.message : String(error) });
  }
}";

#[derive(Deserialize)]
struct Drawn {
    #[serde(default)]
    svg: String,
    error: Option<String>,
}

/// One engine draws every diagram the app shows: starting it costs far more than a diagram.
struct Diagrams {
    engine: Context,
    fonts: std::sync::Arc<Database>,
}

pub fn open(_: &[u8], own: &'static [&'static [u8]]) -> Opened {
    let fonts = svg::fonts(own, true);
    let measurer: &'static Measurer = Box::leak(Box::new(Measurer::new(&fonts)));
    let mut engine = Context::default();
    let failed = |_| Failure::PreviewFailed;
    let measure = NativeFunction::from_copy_closure(move |_, arguments, context| {
        let text = arguments.get_or_undefined(0).to_string(context)?;
        let size = arguments.get_or_undefined(1).to_number(context)?;
        let style = arguments.get_or_undefined(2).to_u32(context)?;
        let width = measurer.width(&text.to_std_string_lossy(), size, style);
        Ok(JsValue::from(width))
    });
    engine
        .register_global_callable(js_string!("measure"), 3, measure)
        .map_err(failed)?;
    engine.eval(Source::from_bytes(PELE)).map_err(failed)?;
    Ok((
        Box::new(Diagrams { engine, fonts }),
        Reply::Ready,
        Vec::new(),
    ))
}

impl Document for Diagrams {
    fn answer(&mut self, request: Request) -> Answer {
        let Request::Diagram {
            source,
            width,
            scale,
            colors,
        } = request
        else {
            return Err(Failure::PreviewFailed);
        };
        let failed = |_| Failure::PreviewFailed;
        self.engine
            .register_global_property(
                js_string!("source"),
                js_string!(source.as_str()),
                Attribute::all(),
            )
            .map_err(failed)?;
        let call = format!("({DRAW})(source, {width})");
        let drawn = self
            .engine
            .eval(Source::from_bytes(&call))
            .and_then(|value| value.to_string(&mut self.engine))
            .map_err(failed)?;
        let drawn: Drawn = serde_json::from_str(&drawn.to_std_string_lossy())
            .map_err(|_| Failure::PreviewFailed)?;
        if let Some(message) = drawn.error {
            return Err(Failure::Diagram(message));
        }
        let svg = resolve(&drawn.svg, &colors.into_iter().collect());
        let tree = svg::parse(svg.as_bytes(), self.fonts.clone())?;
        let shown = if width > 0. {
            tree.size().width().min(width)
        } else {
            tree.size().width()
        };
        svg::paint(&tree, (shown * scale).ceil() as u32)
    }
}

/// The drawing with its CSS variables filled in, and the few properties the SVG painter only
/// reads as attributes.
fn resolve(svg: &str, colors: &HashMap<String, String>) -> String {
    let (style, rest) = svg
        .split_once(" style=\"")
        .and_then(|(before, after)| Some((before, after.split_once('"')?)))
        .map_or(("", svg.to_owned()), |(before, (style, after))| {
            let font = " font-size=\"16\" font-family=\"sans-serif\"";
            (style, format!("{before}{font}{after}"))
        });
    let mut variables = colors.clone();
    for declaration in split(style, ';') {
        if let Some((name, value)) = declaration.split_once(':') {
            let name = if name == "color" {
                "currentColor"
            } else {
                name
            };
            variables.insert(name.to_owned(), value.to_owned());
        }
    }
    let svg = fill(&rest, &variables, 0);
    let current = fill("var(currentColor)", &variables, 0);
    svg.replace("currentColor", &current)
        .replace(" style=\"rx:4px\"", " rx=\"4\"")
}

/// The parts between the separators outside parentheses.
fn split(text: &str, separator: char) -> impl Iterator<Item = &str> {
    let mut depth = 0_i32;
    text.split(move |c| {
        depth += i32::from(c == '(') - i32::from(c == ')');
        depth == 0 && c == separator
    })
}

/// `var(--name, fallback)` replaced by its value; variables may name each other.
fn fill(text: &str, variables: &HashMap<String, String>, depth: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("var(") {
        out.push_str(&rest[..at]);
        let inside = &rest[at + 4..];
        let mut open = 1;
        let end = inside.char_indices().find_map(|(at, c)| {
            open += i32::from(c == '(') - i32::from(c == ')');
            (open == 0).then_some(at)
        });
        let Some(end) = end.filter(|_| depth < 8) else {
            out.push_str("none");
            return out;
        };
        let mut parts = inside[..end].splitn(2, ',');
        let name = parts.next().unwrap_or_default().trim();
        let value = variables.get(name).map(String::as_str).or(parts.next());
        out.push_str(fill(value.unwrap_or("none"), variables, depth + 1).trim());
        rest = &inside[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Text widths in the faces the diagram is painted with.
struct Measurer {
    /// Regular, bold, italic and bold italic of the text face, then the same of the code face.
    faces: Vec<Option<Face>>,
}

struct Face {
    font: FontRef<'static>,
    data: ShaperData,
}

impl Measurer {
    fn new(fonts: &Database) -> Self {
        let mut faces = Vec::new();
        for family in [Family::SansSerif, Family::Monospace] {
            for style in 0..4 {
                let id = fonts.query(&Query {
                    families: &[family, Family::SansSerif],
                    weight: if style & 1 == 0 {
                        Weight::NORMAL
                    } else {
                        Weight::BOLD
                    },
                    style: if style & 2 == 0 {
                        Style::Normal
                    } else {
                        Style::Italic
                    },
                    ..Query::default()
                });
                faces.push(
                    id.and_then(|id| fonts.with_face_data(id, Face::new))
                        .flatten(),
                );
            }
        }
        Self { faces }
    }

    /// `style` is a set of Pele's flags: 1 bold, 2 italic, 4 code.
    fn width(&self, text: &str, size: f64, style: u32) -> f64 {
        match self.faces.get((style & 7) as usize) {
            Some(Some(face)) => face.width(text) * size,
            _ => text.chars().count() as f64 * size * 0.6,
        }
    }
}

impl Face {
    fn new(data: &[u8], index: u32) -> Option<Self> {
        let bytes: &'static [u8] = Vec::leak(data.to_vec());
        let font = FontRef::from_index(bytes, index).ok()?;
        Some(Self {
            data: ShaperData::new(&font),
            font,
        })
    }

    /// The text's width for a size of one.
    fn width(&self, text: &str) -> f64 {
        let shaper = self.data.shaper(&self.font).build();
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.guess_segment_properties();
        let shaped = shaper.shape(buffer, ShapeOptions::new());
        let units = f64::from(shaper.units_per_em().max(1));
        let missing = |cluster: u32| {
            let c = text
                .get(cluster as usize..)
                .and_then(|rest| rest.chars().next());
            // A face of another script draws it: a full square, or about a letter's width.
            if c.is_some_and(|c| c >= '\u{1100}') {
                1.
            } else {
                0.6
            }
        };
        shaped
            .glyph_infos()
            .iter()
            .zip(shaped.glyph_positions())
            .map(|(info, position)| match info.glyph_id {
                0 => missing(info.cluster),
                _ => f64::from(position.x_advance) / units,
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_in_variables_and_draws_every_kind() {
        let colors = HashMap::from([("--pele-bg".to_owned(), "#101010".to_owned())]);
        let svg = resolve(
            "<svg style=\"--_bg:var(--pele-bg,#fff);--_l:var(--pele-line,rgb(1,2,3));color:var(--_l)\"><rect fill=\"var(--_bg)\" stroke=\"currentColor\" style=\"rx:var(--_r,4px)\"/>",
            &colors,
        );
        assert!(
            svg.ends_with("<rect fill=\"#101010\" stroke=\"rgb(1,2,3)\" rx=\"4\"/>"),
            "{svg}"
        );

        let (mut diagrams, _, _) = open(b"", &[]).expect("the engine starts");
        let mut draw = |source: &str| {
            diagrams.answer(Request::Diagram {
                source: source.into(),
                width: 600.,
                scale: 1.,
                colors: Vec::new(),
            })
        };
        for source in [
            "flowchart LR\n A[One] --> B{Two}",
            "sequenceDiagram\n A->>B: Hello",
            "gantt\n section S\n Task :a1, 2024-01-01, 30d",
            "pie\n \"Dogs\" : 3\n \"Cats\" : 1",
        ] {
            let (reply, pixels) = draw(source).expect(source);
            let Reply::Picture { width, height, .. } = reply else {
                panic!("{reply:?}");
            };
            assert_eq!(pixels.len(), (width * height * 4) as usize);
            assert!(
                pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] > 0),
                "{source} is blank"
            );
        }
        assert!(matches!(
            draw("flowchart LR\n A[["),
            Err(Failure::Diagram(_))
        ));
    }
}
