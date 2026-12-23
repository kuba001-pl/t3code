//! PDF files: pages drawn on request, their text for find and selection, and their links.

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::Arc;

use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
};
use hayro::hayro_syntax::object::{Array, Dict, MaybeRef, Name, ObjRef, Object, ObjectIdentifier};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf};
use hayro::kurbo::{Affine, BezPath, Point, Rect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};

use crate::find;
use crate::image::swap_red_blue;
use crate::protocol::{Failure, Link, LinkTarget, PageText, Reply, Request, TextRun};
use crate::{Answer, Document};

const MAX_PAGES: usize = 2000;
const MAX_FIND_TEXT: usize = 4 * 1024 * 1024;
/// `PdfPage` paints at most this many pixels.
const MAX_PIXELS: f64 = 8. * 1024. * 1024.;
/// Glyphs and pictures kept from earlier pages are let go this often.
const CACHED_PAGES: usize = 24;

struct PdfDocument {
    bytes: Arc<Vec<u8>>,
    open: Option<OpenPdf>,
}

/// Leaked: pages borrow their document, and the worker ends with it.
struct OpenPdf {
    pdf: &'static Pdf,
    cache: RenderCache<'static>,
    drawn: usize,
    text: Option<Vec<Vec<char>>>,
    page_ids: HashMap<ObjectIdentifier, usize>,
}

pub fn open(bytes: Vec<u8>) -> (Box<dyn Document>, Reply, Vec<u8>) {
    let mut document = PdfDocument {
        bytes: Arc::new(bytes),
        open: None,
    };
    let reply = document
        .unlock(None)
        .unwrap_or_else(|failure| Reply::Error { failure });
    (Box::new(document), reply, Vec::new())
}

impl PdfDocument {
    fn unlock(&mut self, password: Option<&str>) -> Result<Reply, Failure> {
        let pdf = match Pdf::new_with_password(self.bytes.clone(), password.unwrap_or_default()) {
            Ok(pdf) => pdf,
            Err(LoadPdfError::Decryption(DecryptionError::PasswordProtected)) => {
                return Ok(Reply::Password {
                    incorrect: password.is_some(),
                });
            }
            Err(LoadPdfError::Decryption(_)) => return Err(Failure::EncryptionUnsupported),
            Err(LoadPdfError::Invalid) => return Err(Failure::PdfInvalid),
        };
        let pdf: &'static Pdf = Box::leak(Box::new(pdf));
        let pages = pdf.pages();
        if pages.len() > MAX_PAGES {
            return Err(Failure::PdfTooManyPages);
        }
        let first = pages.first().ok_or(Failure::PdfInvalid)?;
        let reply = Reply::Pdf {
            width: first.render_dimensions().0,
            ratios: pages.iter().map(ratio).collect(),
        };
        self.open = Some(OpenPdf {
            pdf,
            cache: RenderCache::new(),
            drawn: 0,
            text: None,
            page_ids: pages
                .iter()
                .enumerate()
                .filter_map(|(index, page)| Some((page.raw().obj_id()?, index)))
                .collect(),
        });
        Ok(reply)
    }
}

fn ratio(page: &Page<'_>) -> f32 {
    let (width, height) = page.render_dimensions();
    (height / width).clamp(0.001, 1000.)
}

impl Document for PdfDocument {
    fn answer(&mut self, request: Request) -> Answer {
        if let Request::Unlock { password } = request {
            return Ok((self.unlock(Some(&password))?, Vec::new()));
        }
        let open = self.open.as_mut().ok_or(Failure::PdfInvalid)?;
        match request {
            Request::Page { index, width } => open.draw(index, width),
            Request::PageText { index } => {
                let page = open.page(index)?;
                let text = PageText {
                    runs: runs(page),
                    links: open.links(page),
                };
                Ok((Reply::PageText(text), Vec::new()))
            }
            Request::Find { query } => {
                let pages = open.find(&query)?;
                Ok((Reply::Found { pages }, Vec::new()))
            }
            _ => Err(Failure::PreviewFailed),
        }
    }
}

impl OpenPdf {
    fn page(&self, index: usize) -> Result<&'static Page<'static>, Failure> {
        self.pdf.pages().deref().get(index).ok_or(Failure::PdfPage)
    }

    fn draw(&mut self, index: usize, width: u32) -> Answer {
        let page = self.page(index)?;
        if self.drawn == CACHED_PAGES {
            self.drawn = 0;
            self.cache = RenderCache::new();
        }
        self.drawn += 1;
        let ratio = f64::from(ratio(page));
        let width = f64::from(width)
            .min((MAX_PIXELS / ratio).sqrt())
            .min(8192. / ratio)
            .clamp(1., 8192.)
            .floor();
        let height = (width * ratio).ceil().max(1.);
        // The library cuts the scaled size to whole pixels.
        let (w, h) = page.render_dimensions();
        let settings = PixmapSettings {
            x_scale: (width as f32 + 0.01) / w,
            y_scale: (height as f32 + 0.01) / h,
            bg_color: WHITE,
        };
        let pixmap = hayro::render(
            page,
            &self.cache,
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &settings,
        );
        let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
        let mut pixels = pixmap.data_as_u8_slice().to_vec();
        swap_red_blue(&mut pixels);
        let reply = Reply::Picture {
            width,
            height,
            natural: [width, height],
            delays: Vec::new(),
        };
        Ok((reply, pixels))
    }

    fn find(&mut self, query: &str) -> Result<Vec<usize>, Failure> {
        if self.text.is_none() {
            let mut size = 0;
            let mut pages = Vec::new();
            for page in self.pdf.pages().iter() {
                let text = find::page_text(&runs(page));
                size += text.len();
                if size > MAX_FIND_TEXT {
                    return Err(Failure::PdfTooMuchText);
                }
                pages.push(text);
            }
            self.text = Some(pages);
        }
        let pages = self.text.iter().flatten().enumerate();
        Ok(pages
            .filter(|(_, text)| find::includes(text, query))
            .map(|(index, _)| index)
            .collect())
    }

    fn links(&self, page: &Page<'static>) -> Vec<Link> {
        let Some(annotations) = page.raw().get::<Array<'_>>("Annots") else {
            return Vec::new();
        };
        let transform = page.initial_transform(true).to_kurbo();
        annotations
            .iter::<Dict<'_>>()
            .take(2000)
            .filter(|annotation| {
                let kind = annotation.get::<Name<'_>>("Subtype");
                kind.is_some_and(|kind| kind.as_str() == "Link")
            })
            .filter_map(|annotation| {
                let [x0, y0, x1, y1] = annotation
                    .get::<Array<'_>>("Rect")
                    .and_then(|rect| <[f64; 4]>::try_from(rect).ok())?;
                let rect = transform.transform_rect_bbox(Rect::new(x0, y0, x1, y1).abs());
                Some(Link {
                    bounds: fractions(rect, page),
                    target: self.target(&annotation)?,
                })
            })
            .collect()
    }

    fn target(&self, annotation: &Dict<'static>) -> Option<LinkTarget> {
        if let Some(destination) = annotation.get::<Object<'_>>("Dest") {
            return self.destination(destination).map(LinkTarget::Page);
        }
        let action = annotation.get::<Dict<'_>>("A")?;
        match action.get::<Name<'_>>("S")?.as_str() {
            "URI" => {
                let object = action.get::<Object<'_>>("URI")?.into_string()?;
                let url = String::from_utf8_lossy(object.as_bytes()).trim().to_owned();
                let scheme = url.split(':').next()?.to_ascii_lowercase();
                matches!(scheme.as_str(), "http" | "https").then_some(LinkTarget::Url(url))
            }
            "GoTo" => self
                .destination(action.get::<Object<'_>>("D")?)
                .map(LinkTarget::Page),
            _ => None,
        }
    }

    /// `pdfLinkPage`: the page an explicit or named destination is on.
    fn destination(&self, destination: Object<'static>) -> Option<usize> {
        let explicit = match destination {
            Object::Array(array) => array,
            Object::Name(name) => self.named(name.as_ref())?,
            Object::String(name) => self.named(name.as_bytes())?,
            Object::Dict(dict) => dict.get::<Array<'_>>("D")?,
            _ => return None,
        };
        let page = match explicit.raw_iter().next()? {
            MaybeRef::Ref(reference) => *self.page_ids.get(&id(reference))?,
            MaybeRef::NotRef(object) => usize::try_from(object.into_i32()?).ok()?,
        };
        (page < self.pdf.pages().len()).then_some(page)
    }

    fn named(&self, name: &[u8]) -> Option<Array<'static>> {
        let xref = self.pdf.xref();
        let catalog = xref.get::<Dict<'_>>(xref.root_id())?;
        let found = |object: Object<'static>| match object {
            Object::Array(array) => Some(array),
            Object::Dict(dict) => dict.get::<Array<'_>>("D"),
            _ => None,
        };
        if let Some(old) = catalog.get::<Dict<'_>>("Dests")
            && let Some(object) = old.get::<Object<'_>>(name)
        {
            return found(object);
        }
        let mut nodes = vec![catalog.get::<Dict<'_>>("Names")?.get::<Dict<'_>>("Dests")?];
        // A damaged tree can point back at itself.
        for _ in 0..10_000 {
            let node = nodes.pop()?;
            if let Some(names) = node.get::<Array<'_>>("Names") {
                let mut entries = names.iter::<Object<'_>>();
                while let (Some(key), Some(value)) = (entries.next(), entries.next()) {
                    if key.into_string().is_some_and(|key| key.as_bytes() == name) {
                        return found(value);
                    }
                }
            }
            if let Some(kids) = node.get::<Array<'_>>("Kids") {
                nodes.extend(kids.iter::<Dict<'_>>());
            }
        }
        None
    }
}

fn id(reference: ObjRef) -> ObjectIdentifier {
    reference.into()
}

/// A box on a page as fractions of the page's size.
fn fractions(rect: Rect, page: &Page<'_>) -> [f32; 4] {
    let (width, height) = page.render_dimensions();
    [
        rect.x0 as f32 / width,
        rect.y0 as f32 / height,
        rect.width() as f32 / width,
        rect.height() as f32 / height,
    ]
}

fn runs(page: &'static Page<'static>) -> Vec<TextRun> {
    let (width, height) = page.render_dimensions();
    let cache = InterpreterCache::new();
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        Rect::new(0., 0., f64::from(width), f64::from(height)),
        &cache,
        page.xref(),
        InterpreterSettings::default(),
    );
    let mut text = TextDevice::default();
    interpret_page(page, &mut context, &mut text);
    text.finish_run(true);
    text.runs.into_iter().map(|run| run.finish(page)).collect()
}

/// Glyphs on one baseline that follow each other.
struct Line {
    text: String,
    bounds: Rect,
    /// The right edge of each character along the line.
    edges: Vec<f64>,
    start: Point,
    end: Point,
    size: f64,
    ends_line: bool,
}

impl Line {
    fn finish(self, page: &Page<'_>) -> TextRun {
        let length = self.start.distance(self.end).max(f64::EPSILON);
        TextRun {
            text: self.text,
            bounds: fractions(self.bounds, page),
            edges: self
                .edges
                .iter()
                .map(|edge| (edge / length).clamp(0., 1.) as f32)
                .collect(),
            rtl: false,
            ends_line: self.ends_line,
        }
    }
}

/// Reads a page's text the way pdf.js cuts it into runs.
#[derive(Default)]
struct TextDevice {
    runs: Vec<Line>,
    line: Option<Line>,
}

impl TextDevice {
    fn finish_run(&mut self, ends_line: bool) {
        if let Some(mut line) = self.line.take() {
            line.ends_line = ends_line;
            self.runs.push(line);
        }
    }

    fn glyph(&mut self, text: &str, transform: Affine, advance: f64) {
        let origin = transform * Point::ZERO;
        let end = transform * Point::new(advance, 0.);
        let size = (transform * Point::new(0., 1000.)).distance(origin);
        if !size.is_finite() || !origin.is_finite() || !end.is_finite() || size <= 0. {
            return;
        }
        let bounds = [(0., -220.), (advance, -220.), (0., 780.), (advance, 780.)]
            .map(|(x, y)| transform * Point::new(x, y))
            .into_iter()
            .fold(Rect::from_points(origin, end), |bounds, point| {
                bounds.union_pt(point)
            });
        if let Some(line) = &mut self.line {
            let along = (line.end - line.start).normalize();
            let step = origin - line.end;
            let (ahead, aside) = (step.dot(along), step.cross(along).abs());
            let same = (line.size - size).abs() < size * 0.2;
            if !along.is_finite() || aside > size * 0.3 {
                self.finish_run(aside > size * 0.6 || !along.is_finite());
            } else if !same || ahead < -size * 0.5 || ahead > size * 2. {
                if ahead > size * 0.15 {
                    line.push(" ", line.end);
                }
                self.finish_run(false);
            } else if ahead > size * 0.15 && !line.text.ends_with(' ') && !text.starts_with(' ') {
                line.push(" ", origin);
            }
        }
        let line = self.line.get_or_insert_with(|| Line {
            text: String::new(),
            bounds,
            edges: Vec::new(),
            start: origin,
            end: origin,
            size,
            ends_line: false,
        });
        line.bounds = line.bounds.union(bounds);
        line.push(text, end);
    }
}

impl Line {
    fn push(&mut self, text: &str, end: Point) {
        self.end = end;
        let edge = self.start.distance(end);
        self.text.push_str(text);
        self.edges.extend(text.chars().map(|_| edge));
    }
}

impl<'a> Device<'a> for TextDevice {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            let Some(text) = glyph.as_unicode() else {
                continue;
            };
            let advance = match &**glyph {
                Glyph::Outline(glyph) => glyph.advance_width(),
                Glyph::Type3(glyph) => glyph.advance_width(),
            };
            let mut buffer = [0; 4];
            let text = match &text {
                hayro::hayro_interpret::hayro_cmap::BfString::Char(c) => {
                    &*c.encode_utf8(&mut buffer)
                }
                hayro::hayro_interpret::hayro_cmap::BfString::String(text) => text,
            };
            self.glyph(
                text,
                props.transform * glyph.transform(),
                f64::from(advance.unwrap_or(600.)),
            );
        }
    }

    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}
