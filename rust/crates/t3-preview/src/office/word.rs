//! Word files (`word-document.ts`), with the text layer of `word-text.ts`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::iter;

use betteroffice_fonts::{FontManager, FontSource, LastResortOffice};
use docx_edit::EngineSession;
use docx_edit::layout_request::{measurement, region_layout_request};
use docx_layout::display_list::{
    DisplayPage, DocAttrs, GlyphRunPrimitive, PARAGRAPH_MARK_FACE, Primitive, TextRunPrimitive,
};
use docx_layout::measure_blocks::FontRequirement;
use docx_layout::with_measure_font_store;
use docx_raster::{GlyphCache, ImageCache, ImageMap, RenderResources, render_page_cached_scaled};
use ooxml_text::{FontId, FontStore};
use serde_json::{Number, Value, json};

use super::{fonts, is_external, picture, scale};
use crate::protocol::{Failure, Link, LinkTarget, OfficePage, PageText, Reply, Request, TextRun};
use crate::{Answer, Document, Opened};

const MAX_PAGES: usize = 1000;
const PAGE_GAP: f64 = 24.;
/// The family layout measures a run with when it names none.
const DEFAULT_FAMILY: &str = "Calibri";
const MAX_FONT: usize = 32 * 1024 * 1024;
const MAX_FACES: usize = 256;
/// The text layer's line box over its baseline, in ems: 1.2 lines of a sans-serif face.
const LINE: f64 = 1.2;
const ABOVE: f64 = (LINE + 0.905 - 0.212) / 2.;

struct Word {
    engine: EngineSession,
    fonts: Fonts,
    pages: Vec<OfficePage>,
    /// The page drawn last.
    page: Option<(usize, DisplayPage)>,
    glyphs: GlyphCache,
    images: ImageCache,
    /// The body's paragraphs in order, and the one each bookmark is in.
    paragraphs: Vec<String>,
    bookmarks: HashMap<String, usize>,
}

pub fn open(bytes: &[u8]) -> Opened {
    let options = docx_parse::S9ParseOptions {
        detect_variables: false,
        ..Default::default()
    };
    let invalid = |_| Failure::OfficeInvalid;
    let parsed =
        docx_parse::parse_docx_s9_wire(bytes, options).map_err(|_| Failure::OfficeInvalid)?;
    let package =
        serde_json::to_value(parsed.document.package).map_err(|_| Failure::OfficeInvalid)?;
    let engine = EngineSession::new(1);
    docx_edit::seed_from_docx(engine.doc(), bytes).map_err(invalid)?;

    let mut request = region_layout_request(&package, PAGE_GAP);
    request["measurement"] = measurement(&package);
    let requirements = engine
        .layout_font_requirements_json(&request.to_string())
        .map_err(invalid)?;
    let requirements = requirements_of(&requirements).ok_or(Failure::OfficeInvalid)?;
    let mut fonts = Fonts::new(&package).ok_or(Failure::OfficeRender)?;
    fonts.resolve(&requirements);
    let chains = fonts.layout_chains(&requirements);
    request["measurement"]["fontChains"] = json!(chains);
    let request = request.to_string();
    let pages = with_measure_font_store(&mut fonts.store, || {
        engine.layout_document_with_regions_retained(&request)?;
        let layout = engine.retained_layout_json()?;
        serde_json::from_str::<Value>(&layout).map_err(|error| error.to_string())
    });
    let pages = page_sizes(&pages.map_err(|_| Failure::OfficeRender)?);
    if pages.is_empty() {
        return Err(Failure::WordNoPages);
    }
    if pages.len() > MAX_PAGES {
        return Err(Failure::WordTooManyPages);
    }

    let mut word = Word {
        engine,
        fonts,
        pages: pages.clone(),
        page: None,
        glyphs: GlyphCache::default(),
        images: ImageCache::default(),
        paragraphs: Vec::new(),
        bookmarks: HashMap::new(),
    };
    word.read_paragraphs(&package["document"]);
    let reply = Reply::Office {
        slides: false,
        pages,
    };
    Ok((Box::new(word), reply, Vec::new()))
}

fn requirements_of(json: &str) -> Option<Vec<FontRequirement>> {
    let list: Vec<Value> = serde_json::from_str(json).ok()?;
    let read = |value: &Value| FontRequirement {
        key: value["key"].as_str().unwrap_or_default().to_owned(),
        family: value["family"]
            .as_str()
            .unwrap_or(DEFAULT_FAMILY)
            .to_owned(),
        bold: value["bold"].as_bool().unwrap_or_default(),
        italic: value["italic"].as_bool().unwrap_or_default(),
        scripts: value["scripts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|script| script.as_str().map(str::to_owned))
            .collect(),
        characters: Default::default(),
    };
    Some(list.iter().map(read).collect())
}

fn page_sizes(reply: &Value) -> Vec<OfficePage> {
    let layout = reply.get("layout").unwrap_or(reply);
    let side = |page: &Value, name: &str| page["size"][name].as_f64().unwrap_or(1.) as f32;
    let pages = layout["pages"].as_array().into_iter().flatten();
    pages
        .map(|page| OfficePage {
            size: [side(page, "w"), side(page, "h")],
            hidden: false,
            notes: None,
        })
        .collect()
}

impl Document for Word {
    fn answer(&mut self, request: Request) -> Answer {
        match request {
            Request::Page { index, width } => self.draw(index, width),
            Request::PageText { index } => {
                let page = self.page(index)?;
                Ok((Reply::PageText(page_text(page)), Vec::new()))
            }
            Request::Bookmark { name } => {
                let place = self.find(&name);
                Ok((Reply::Place { place }, Vec::new()))
            }
            _ => Err(Failure::PreviewFailed),
        }
    }
}

impl Word {
    fn page(&mut self, index: usize) -> Result<&DisplayPage, Failure> {
        if self.page.as_ref().is_none_or(|(at, _)| *at != index) {
            let page = self.build(index).ok_or(Failure::OfficeRender)?;
            self.page = Some((index, page));
        }
        self.page
            .as_ref()
            .map(|(_, page)| page)
            .ok_or(Failure::OfficeRender)
    }

    fn build(&mut self, index: usize) -> Option<DisplayPage> {
        if index >= self.pages.len() {
            return None;
        }
        let chains = self.fonts.layout_chains(&[]);
        let engine = &self.engine;
        let list = with_measure_font_store(&mut self.fonts.store, || {
            engine.retained_page_display_list(&chains, index)
        });
        let (mut list, _) = list.ok()?;
        (index < list.pages.len()).then(|| list.pages.swap_remove(index))
    }

    fn draw(&mut self, index: usize, width: u32) -> Answer {
        let page = self.page(index)?.clone();
        self.fonts.resolve(&text_requirements(&page));
        let scale = scale(self.pages[index].size, width);
        let list = docx_layout::display_list::DisplayList {
            contract_version: None,
            pages: vec![page],
        };
        // The document's own pictures come with the page.
        let images = ImageMap::new();
        let resources = RenderResources::new(&self.fonts.store, &self.fonts.chains, &images);
        let drawn = render_page_cached_scaled(
            &list,
            0,
            &resources,
            &mut self.glyphs,
            &mut self.images,
            scale,
        );
        picture(&drawn.map_err(|_| Failure::OfficeRender)?.bytes)
    }

    fn read_paragraphs(&mut self, document: &Value) {
        let mut pending = vec![document];
        while let Some(value) = pending.pop() {
            match value {
                Value::Array(items) => pending.extend(items.iter().rev()),
                Value::Object(fields) => {
                    if fields.get("type").and_then(Value::as_str) == Some("paragraph") {
                        self.read_paragraph(value);
                    }
                    pending.extend(fields.values().rev());
                }
                _ => {}
            }
        }
    }

    fn read_paragraph(&mut self, paragraph: &Value) {
        let index = self.paragraphs.len();
        let id = paragraph["paraId"].as_str().unwrap_or_default();
        self.paragraphs.push(id.to_owned());
        let marks = paragraph["bookmarks"].as_array().into_iter().flatten();
        let inline = paragraph["content"].as_array().into_iter().flatten();
        for mark in marks.chain(inline.filter(|item| item["type"] == "bookmarkStart")) {
            if let Some(name) = mark["name"].as_str() {
                self.bookmarks.entry(name.to_owned()).or_insert(index);
            }
        }
    }

    /// The page and height of the first text at or after a bookmark's paragraph.
    fn find(&mut self, name: &str) -> Option<(usize, f32)> {
        let Some(&from) = self.bookmarks.get(name) else {
            // Word's reserved bookmark for the start of the document.
            return (name == "_top").then_some((0, 0.));
        };
        let order: HashMap<String, usize> = (self.paragraphs[from..].iter())
            .enumerate()
            .map(|(place, id)| (id.clone(), place))
            .collect();
        for index in 0..self.pages.len() {
            let page = self.build(index)?;
            let texts = page.primitives.iter().filter_map(Piece::read);
            let first = texts
                .filter_map(|piece| Some((*order.get(piece.paragraph?)?, piece)))
                .min_by_key(|(place, piece)| (*place, piece.start));
            if let Some((_, piece)) = first {
                return Some((index, piece.top() as f32));
            }
        }
        None
    }
}

/// The faces the document's families are measured and drawn with (betteroffice's own registry,
/// which it keeps to itself), and the machine's for characters none of them has.
struct Fonts {
    manager: FontManager,
    store: FontStore,
    chains: HashMap<String, Vec<FontId>>,
    resolved: HashSet<(String, Vec<String>)>,
    views: HashMap<(FontId, String), FontId>,
    /// The faces a chain draws its own family with.
    own: HashSet<(String, FontId)>,
    /// The characters of the text past Latin.
    rare: Vec<char>,
    machine: Vec<FontId>,
}

impl Fonts {
    fn new(package: &Value) -> Option<Self> {
        let source = fonts::source().unwrap_or(FontSource::Backstop);
        let mut rare = BTreeSet::new();
        let mut pending = vec![package];
        while let Some(value) = pending.pop() {
            match value {
                Value::Array(items) => pending.extend(items),
                Value::Object(fields) => {
                    if let Some(Value::String(text)) = fields.get("text") {
                        rare.extend(text.chars().filter(|c| *c as u32 > 0x24f));
                    }
                    pending.extend(fields.values());
                }
                _ => {}
            }
        }
        Some(Self {
            manager: FontManager::new(&source, Default::default()).ok()?,
            store: FontStore::default(),
            chains: HashMap::new(),
            resolved: HashSet::new(),
            views: HashMap::new(),
            own: HashSet::new(),
            rare: rare.into_iter().collect(),
            machine: Vec::new(),
        })
    }

    fn register(&mut self, bytes: &[u8]) -> Option<FontId> {
        let full = self.store.face_count() >= MAX_FACES && self.store.find_face(bytes).is_none();
        if bytes.len() > MAX_FONT || full {
            return None;
        }
        self.store.register_slice(bytes).ok()
    }

    /// `base` measured as Word measures `family`.
    fn measured_as(&mut self, base: FontId, family: &str) -> FontId {
        let owner = self.store.byte_owner(base).unwrap_or(base);
        let key = (owner, family.trim().to_lowercase());
        if let Some(view) = self.views.get(&key) {
            return *view;
        }
        let view = self.store.register_named_substitute(base, family);
        let view = view.unwrap_or(base);
        self.views.insert(key, view);
        view
    }

    fn resolve(&mut self, requirements: &[FontRequirement]) {
        let mut changed = false;
        for request in requirements {
            let key = chain_key(&request.family, request.bold, request.italic);
            if !(self.resolved).insert((key.clone(), request.scripts.clone())) {
                continue;
            }
            changed = true;
            let family = match request.family.trim() {
                "" => DEFAULT_FAMILY,
                _ => request.family.as_str(),
            };
            let (bold, italic) = (request.bold, request.italic);
            let office = LastResortOffice::Word;
            let (faces, glyph) = (self.manager).resolve_with_glyph_fallback(
                family,
                bold,
                italic,
                &request.scripts,
                office,
            );
            let primary = self.manager.resolves_family_face(family, bold, italic);
            let own = (!request.scripts.is_empty())
                .then(|| self.manager.resolve(family, bold, italic, &[], office));
            let (mut deferred, mut scripts) = (None, Vec::new());
            for (index, face) in faces.into_iter().enumerate() {
                let Some(base) = face.load().ok().and_then(|bytes| self.register(&bytes)) else {
                    continue;
                };
                let same = |known: &betteroffice_fonts::FontFaceHandle| {
                    known.family == face.family
                        && known.bold == face.bold
                        && known.italic == face.italic
                };
                if own.as_ref().is_some_and(|own| !own.iter().any(same)) {
                    scripts.push(base);
                    continue;
                }
                let id = self.measured_as(base, face.measure_as.as_deref().unwrap_or(family));
                if primary && index == 0 {
                    self.own.insert((key.clone(), id));
                }
                if glyph == Some(index) {
                    deferred = Some(id);
                } else {
                    self.add(&key, id);
                }
            }
            for id in deferred.into_iter().chain(scripts) {
                self.add(&key, id);
            }
        }
        if changed {
            self.fall_back();
        }
    }

    fn add(&mut self, key: &str, id: FontId) {
        let chain = self.chains.entry(key.to_owned()).or_default();
        if !chain.contains(&id) {
            chain.push(id);
        }
    }

    /// Characters no face of a chain has, such as Thai ones, come from the machine's fonts.
    fn fall_back(&mut self) {
        let store = &self.store;
        let has = |id: &FontId, c| store.covers(*id, c).unwrap_or_default();
        let missing = self.rare.iter().copied().filter(|c| {
            let lacks = |chain: &Vec<FontId>| !chain.iter().any(|id| has(id, *c));
            !self.machine.iter().any(|id| has(id, *c)) && self.chains.values().any(lacks)
        });
        let missing: Vec<char> = missing.collect();
        if !missing.is_empty() {
            for bytes in fonts::covering(&missing) {
                let id = self.register(&bytes);
                self.machine.extend(id);
            }
            // What no font has is not looked for again.
            self.rare.retain(|c| !missing.contains(c));
        }
        for chain in self.chains.values_mut() {
            chain.retain(|id| !self.machine.contains(id));
            chain.extend(&self.machine);
        }
    }

    fn layout_chains(&self, requirements: &[FontRequirement]) -> BTreeMap<String, Vec<u32>> {
        let raw = |ids: &Vec<FontId>| ids.iter().map(|id| id.to_u32()).collect();
        let chains = self.chains.iter();
        let mut chains: BTreeMap<_, Vec<u32>> =
            chains.map(|(key, ids)| (key.clone(), raw(ids))).collect();
        let key = chain_key(DEFAULT_FAMILY, false, false);
        let named = requirements.iter().any(|requirement| {
            chain_key(&requirement.family, requirement.bold, requirement.italic) == key
        });
        if let Some(&head) = self.chains.get(&key).and_then(|chain| chain.first())
            && named
            && self.own.contains(&(key, head))
        {
            chains.insert(PARAGRAPH_MARK_FACE.to_owned(), vec![head.to_u32()]);
        }
        chains
    }
}

fn chain_key(family: &str, bold: bool, italic: bool) -> String {
    let family = family.trim().to_lowercase();
    format!("{family}|{}|{}", u8::from(bold), u8::from(italic))
}

/// Every primitive of a page that reads as text, region by region.
fn regions(page: &DisplayPage) -> impl Iterator<Item = &[Primitive]> {
    let marks = page.watermark_primitive_count.unwrap_or_default();
    let header = page
        .header
        .iter()
        .map(|region| region.primitives.as_slice());
    let footer = page
        .footer
        .iter()
        .map(|region| region.primitives.as_slice());
    let notes = page
        .note_areas
        .iter()
        .map(|area| area.primitives.as_slice());
    header
        .chain(iter::once(
            &page.primitives[marks.min(page.primitives.len())..],
        ))
        .chain(notes)
        .chain(footer)
}

/// The faces of text the layout left to be drawn by family, such as list numbers.
fn text_requirements(page: &DisplayPage) -> Vec<FontRequirement> {
    regions(page)
        .chain(iter::once(page.primitives.as_slice()))
        .flatten()
        .filter_map(|primitive| match primitive {
            Primitive::Text(run) => text_requirement(run),
            _ => None,
        })
        .collect()
}

/// The size, style words and first family of a CSS font shorthand.
fn font_of(font: &str) -> Option<(f64, &str, &str)> {
    let (style, family) = font.split_once("px")?;
    let size = style.split_whitespace().last()?.parse().ok()?;
    let family = family.split(',').next()?.trim().trim_matches(['\'', '"']);
    Some((size, style, family))
}

fn text_requirement(run: &TextRunPrimitive) -> Option<FontRequirement> {
    let (_, style, family) = font_of(&run.font)?;
    let has = |test: fn(&str) -> bool| style.split_whitespace().any(test);
    let bold = has(|word| {
        matches!(word, "bold" | "bolder") || word.parse::<u16>().is_ok_and(|weight| weight >= 600)
    });
    let italic = has(|word| matches!(word, "italic" | "oblique"));
    let own = ooxml_text::paragraph_scripts_with_han_fallback([run.text.as_str()], false);
    let mut scripts = run.scripts.as_deref().cloned().unwrap_or_default();
    let regional = scripts
        .iter()
        .any(|script| matches!(script.as_str(), "cjk-jp" | "cjk-kr" | "cjk-tc"));
    for script in own {
        if !(regional && script == "cjk-sc" || scripts.contains(&script)) {
            scripts.push(script);
        }
    }
    Some(FontRequirement {
        key: chain_key(family, bold, italic),
        family: family.to_owned(),
        bold,
        italic,
        scripts,
        characters: Default::default(),
    })
}

/// A run of text on the page (`Piece`).
#[derive(Clone)]
struct Piece<'a> {
    text: String,
    left: f64,
    right: f64,
    baseline: f64,
    size: f64,
    /// Each character's right edge on the page; its left edge from right to left.
    edges: Vec<f64>,
    rtl: bool,
    rotated: bool,
    href: Option<&'a str>,
    line: (Option<&'a str>, Option<u64>, Option<(u64, u64)>),
    /// A list item's number or bullet, which Word follows with a tab.
    marker: bool,
    paragraph: Option<&'a str>,
    start: Option<i64>,
    end: Option<i64>,
    order: Option<u64>,
}

fn number(value: Option<&Number>) -> f64 {
    value.and_then(Number::as_f64).unwrap_or_default()
}

impl<'a> Piece<'a> {
    fn read(primitive: &'a Primitive) -> Option<Self> {
        match primitive {
            Primitive::GlyphRun(run) => Self::glyphs(run),
            Primitive::Text(run) => Self::plain(run),
            _ => None,
        }
        .filter(|piece| {
            [piece.left, piece.right, piece.baseline, piece.size]
                .iter()
                .all(|value| value.is_finite())
                && piece.right > piece.left
                && piece.size > 0.
        })
    }

    fn glyphs(run: &'a GlyphRunPrimitive) -> Option<Self> {
        // Marks sit off the baseline with no advance; the first glyph that advances sits on it.
        let base = (run.glyphs.iter())
            .find(|glyph| glyph.advance != 0.)
            .or(run.glyphs.first())?;
        let left = run
            .glyphs
            .iter()
            .map(|glyph| glyph.x)
            .fold(f64::MAX, f64::min);
        let ends = run.glyphs.iter().map(|glyph| glyph.x + glyph.advance);
        let right = ends.fold(f64::MIN, f64::max);
        let mut piece = Self::new(&run.text, &run.attrs, left, right, base.y, run.size)?;
        piece.rtl |= run.rtl == Some(true);
        piece.rotated = number(run.rotation_deg.as_ref()) != 0.;
        // A cluster's characters share its glyphs' width.
        let mut clusters: BTreeMap<usize, (f64, f64)> = BTreeMap::new();
        for glyph in &run.glyphs {
            let (from, to) = (glyph.x, glyph.x + glyph.advance);
            let span = clusters.entry(glyph.cluster as usize).or_insert((from, to));
            *span = (span.0.min(from), span.1.max(to));
        }
        let starts: Vec<usize> = clusters.keys().copied().collect();
        piece.edges.clear();
        for (index, (start, (from, to))) in clusters.into_iter().enumerate() {
            let end = starts.get(index + 1).copied().unwrap_or(run.text.len());
            let count = run.text.get(start..end)?.chars().count();
            piece.edges.extend((1..=count).map(|at| {
                let part = at as f64 / count as f64 * (to - from);
                if piece.rtl { to - part } else { from + part }
            }));
        }
        (piece.edges.len() == piece.text.chars().count()).then_some(piece)
    }

    fn plain(run: &'a TextRunPrimitive) -> Option<Self> {
        let (size, ..) = font_of(&run.font)?;
        let left = number(Some(&run.x));
        let right = left + number(Some(&run.width));
        let baseline = number(Some(&run.baseline_y));
        let mut piece = Self::new(&run.text, &run.attrs, left, right, baseline, size)?;
        piece.rtl |= run.rtl == Some(true);
        piece.rotated = number(run.rotation_deg.as_ref()) != 0.;
        let count = piece.text.chars().count();
        piece.edges = (1..=count)
            .map(|at| {
                let part = at as f64 / count as f64 * (right - left);
                if piece.rtl { right - part } else { left + part }
            })
            .collect();
        Some(piece)
    }

    fn new(
        text: &str,
        attrs: &'a DocAttrs,
        left: f64,
        right: f64,
        baseline: f64,
        size: f64,
    ) -> Option<Self> {
        if text.is_empty() || attrs.decorative == Some(true) {
            return None;
        }
        Some(Self {
            text: text.to_owned(),
            left,
            right,
            baseline,
            size,
            edges: Vec::new(),
            rtl: attrs.bidi_level.unwrap_or_default() % 2 == 1,
            rotated: false,
            href: attrs.href.as_deref().filter(|href| target(href).is_some()),
            line: (
                attrs.block_key.as_deref(),
                attrs.line_index,
                attrs.cell.as_ref().map(|cell| (cell.row, cell.col)),
            ),
            marker: attrs.list_marker == Some(true),
            paragraph: attrs.para_id.as_deref(),
            start: attrs.doc_start,
            end: attrs.doc_end,
            order: attrs.logical_order,
        })
    }

    fn top(&self) -> f64 {
        self.baseline - self.size * ABOVE
    }

    fn joins(&self, next: &Self) -> bool {
        let gap = if next.rtl {
            self.left - next.right
        } else {
            next.left - self.right
        };
        !(self.marker || next.marker || self.rotated || next.rotated)
            && self.href == next.href
            && self.rtl == next.rtl
            && (self.size - next.size).abs() <= 0.01
            && self.end.is_some()
            && self.end == next.start
            && gap.abs() < next.size * 0.35
    }

    /// Neighbours with a gap between them and no space beside it read as separate words.
    fn separated(&self, next: &Self) -> bool {
        if self.text.ends_with(char::is_whitespace) || next.text.starts_with(char::is_whitespace) {
            return false;
        }
        let gap = (next.left - self.right).max(self.left - next.right);
        self.marker || gap > next.size * 0.35
    }
}

/// `wordLink`.
fn target(href: &str) -> Option<LinkTarget> {
    if let Some(name) = href.strip_prefix('#') {
        return (!name.is_empty()).then(|| LinkTarget::Bookmark(name.to_owned()));
    }
    is_external(href).then(|| LinkTarget::Url(href.trim().to_owned()))
}

fn page_text(page: &DisplayPage) -> PageText {
    let [width, height] = [&page.width, &page.height].map(|side| number(Some(side)).max(1.));
    let mut text = PageText::default();
    for region in regions(page) {
        let lines = lines(region);
        for (index, line) in lines.iter().enumerate() {
            let next = lines.get(index + 1).and_then(|line| line.first());
            let last = line.last().and_then(|piece| piece.end);
            // A line that wraps inside its paragraph runs on into the next.
            let wraps = last.is_some() && next.is_some_and(|next| next.start == last);
            for (at, piece) in line.iter().enumerate() {
                let mut content = piece.text.clone();
                let length = piece.right - piece.left;
                let mut edges: Vec<f32> = (piece.edges.iter())
                    .map(|edge| {
                        let from = if piece.rtl {
                            piece.right - edge
                        } else {
                            edge - piece.left
                        };
                        (from / length).clamp(0., 1.) as f32
                    })
                    .collect();
                if line.get(at + 1).is_some_and(|next| piece.separated(next)) {
                    content.push('\t');
                    edges.push(1.);
                }
                let bounds = [
                    (piece.left / width) as f32,
                    (piece.top() / height) as f32,
                    (length / width) as f32,
                    (piece.size * LINE / height) as f32,
                ];
                if let Some(target) = piece.href.and_then(target) {
                    text.links.push(Link { bounds, target });
                }
                text.runs.push(TextRun {
                    text: content,
                    bounds,
                    edges,
                    rtl: piece.rtl,
                    ends_line: at + 1 == line.len() && !wraps,
                });
            }
        }
    }
    text
}

/// A region's lines, each in the order it is read with the pieces that run on joined.
fn lines(region: &[Primitive]) -> Vec<Vec<Piece<'_>>> {
    let mut lines: Vec<Vec<Piece>> = Vec::new();
    for piece in region.iter().filter_map(Piece::read) {
        match lines.last_mut() {
            Some(line)
                if line[0].line == piece.line
                    && (line[0].baseline - piece.baseline).abs() < line[0].size * 0.6 =>
            {
                line.push(piece);
            }
            _ => lines.push(vec![piece]),
        }
    }
    lines.into_iter().map(joined).collect()
}

fn joined(mut line: Vec<Piece<'_>>) -> Vec<Piece<'_>> {
    if line.iter().all(|piece| piece.start.is_some()) {
        line.sort_by_key(|piece| piece.start);
    } else if line.iter().all(|piece| piece.order.is_some()) {
        line.sort_by_key(|piece| piece.order);
    }
    let mut merged: Vec<Piece> = Vec::new();
    for piece in line {
        match merged.last_mut() {
            Some(last) if last.joins(&piece) => {
                last.text.push_str(&piece.text);
                last.edges.extend(piece.edges);
                last.left = last.left.min(piece.left);
                last.right = last.right.max(piece.right);
                last.end = piece.end;
            }
            _ => merged.push(piece),
        }
    }
    merged
}
