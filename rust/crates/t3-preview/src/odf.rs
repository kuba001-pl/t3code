//! OpenDocument files (`openDocument`): text and presentations as HTML, spreadsheets as the
//! values of their cells.

use std::collections::{HashMap, HashSet};

use roxmltree::Node;

use crate::archive::Archive;
use crate::document::{self, Pages, escape, is_picture};
use crate::protocol::{DocumentPage, Failure, Reply, Sheet};
use crate::xml::{self, attr, find, name, repeat, spaces, text};
use crate::{Answer, Document, Opened};

const MAX_ROWS: u64 = 500;
const MAX_COLUMNS: u64 = 50;
const MAX_PAGES: usize = 500;
const MAX_SHEETS: usize = 100;
const MAX_CELL: usize = 10_000;
const MAX_CELLS: usize = 8 * 1024 * 1024;
const MAX_HTML: usize = 16 * 1024 * 1024;

pub fn open(file: &str, archive: Archive) -> Opened {
    let content = archive.file("content.xml").transpose()?;
    let content = content.filter(|content| !content.is_empty());
    let content = xml::decode(&content.ok_or(Failure::OdfNoContent)?)?;
    let content = xml::parse(&content)?;
    let root = content.root();
    if file.ends_with(".ods") {
        let sheets = sheets(root)?;
        return Ok((Box::new(Sheets), Reply::Sheets { sheets }, Vec::new()));
    }
    let slides = file.ends_with(".odp");
    // Named styles only decide numbering, marks and hidden text, so a bad part loses them.
    let styles = archive.file("styles.xml").and_then(Result::ok);
    let styles = styles.and_then(|styles| xml::decode(&styles).ok());
    let styles = styles.as_deref().and_then(|styles| xml::parse(styles).ok());
    let styles = styles.as_ref().map(|styles| styles.root());
    let (pages, pictures) = pages(root, styles, slides)?;
    let reply = Reply::Document { slides, pages };
    let shown = Pages {
        archive: Some(archive),
        pictures,
    };
    Ok((Box::new(shown), reply, Vec::new()))
}

/// The pages of a text or the slides of a presentation, and the paths of their pictures.
fn pages(
    root: Node,
    styles: Option<Node>,
    slides: bool,
) -> Result<(Vec<DocumentPage>, Vec<String>), Failure> {
    let pages = if slides {
        find(root, ("draw", "page"), None)
    } else {
        find(root, ("office", "text"), None)
    };
    if pages.is_empty() || pages.len() > MAX_PAGES {
        return Err(Failure::OdfPageCount);
    }
    let mut writer = Writer::new(root, styles, slides);
    let mut shown = Vec::new();
    for (index, page) in pages.into_iter().enumerate() {
        writer.slide = slides.then_some(index + 1);
        let mut blocks = Vec::new();
        for child in page.children() {
            let mut html = String::new();
            writer.node(child, &Place::default(), &mut html)?;
            if !html.trim().is_empty() {
                blocks.push(html);
            }
        }
        let notes = std::mem::take(&mut writer.notes);
        if !notes.is_empty() {
            blocks.push("<hr>".into());
            blocks.extend(notes);
        }
        let title = attr(page, "draw:name").filter(|title| !title.trim().is_empty());
        shown.push(document::page(title.map(str::to_owned), blocks));
    }
    Ok((shown, writer.pictures))
}

/// Everything about a workbook is in the first answer.
struct Sheets;

impl Document for Sheets {
    fn answer(&mut self, _: crate::protocol::Request) -> Answer {
        Err(Failure::PreviewFailed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Family {
    Text,
    Paragraph,
    Graphic,
    Presentation,
}

/// ODF 1.3 Part 3 §19.510: `parent-style-name` names a common style, never an automatic one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Origin {
    Automatic,
    Common,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Raised {
    Above,
    Below,
}

/// What a style says about its text; `None` where it says nothing.
#[derive(Default)]
struct Marks {
    bold: bool,
    italic: bool,
    underline: Option<bool>,
    strike: Option<bool>,
    raised: Option<Option<Raised>>,
}

/// What an element's text inherits from where it stands.
#[derive(Clone, Default)]
struct Place<'a> {
    alt: String,
    /// The list's style and how deep it is; a list in a cell, frame or note starts again.
    list: (&'a str, u32),
    in_numbered: bool,
    hidden: bool,
    raised: Option<Raised>,
    underline: bool,
    strike: bool,
    /// In a table cell, whose blocks are lines of one paragraph.
    in_cell: bool,
}

struct Writer<'a, 'i> {
    styles: HashMap<(Origin, Family, &'a str), Node<'a, 'i>>,
    lists: HashMap<&'a str, Node<'a, 'i>>,
    /// Impress marks a layer hidden on screen once; its objects only name the layer.
    hidden_layers: HashSet<&'a str>,
    /// Impress saves a slide number field as the placeholder `<number>`.
    slide: Option<usize>,
    notes: Vec<String>,
    pictures: Vec<String>,
    /// The last number of each numbered list, by its style and level or by its id.
    ends: HashMap<String, i64>,
    size: usize,
}

impl<'a, 'i> Writer<'a, 'i> {
    fn new(root: Node<'a, 'i>, named: Option<Node<'a, 'i>>, slides: bool) -> Self {
        let body = Some(("office", "body"));
        let common = named.map(|named| find(named, ("office", "styles"), None));
        let common = common.unwrap_or_default();
        let parts = common
            .iter()
            .map(|part| (Origin::Common, *part))
            .chain([(Origin::Automatic, root)]);
        let mut styles = HashMap::new();
        let mut lists = HashMap::new();
        for (origin, part) in parts {
            for list in find(part, ("text", "list-style"), body) {
                if let Some(name) = attr(list, "style:name") {
                    lists.insert(name, list);
                }
            }
            for style in find(part, ("style", "style"), body) {
                let family = match attr(style, "style:family") {
                    Some("text") => Family::Text,
                    Some("paragraph") => Family::Paragraph,
                    Some("graphic") => Family::Graphic,
                    Some("presentation") => Family::Presentation,
                    _ => continue,
                };
                if let Some(name) = attr(style, "style:name") {
                    styles.insert((origin, family, name), style);
                }
            }
        }
        let layers = named.filter(|_| slides);
        let layers = layers.map(|named| find(named, ("draw", "layer"), None));
        let hidden = |layer: &Node| {
            let display = attr(*layer, "draw:display").unwrap_or_default();
            matches!(display.trim(), "none" | "printer")
        };
        Self {
            styles,
            lists,
            hidden_layers: layers
                .into_iter()
                .flatten()
                .filter(hidden)
                .filter_map(|layer| attr(layer, "draw:name"))
                .collect(),
            slide: None,
            notes: Vec::new(),
            pictures: Vec::new(),
            ends: HashMap::new(),
            size: 0,
        }
    }

    /// A style and the ones it is based on, nearest first.
    fn chain(&self, family: Family, name: &'a str) -> Vec<Node<'a, 'i>> {
        let common = |name| self.styles.get(&(Origin::Common, family, name)).copied();
        let own = self.styles.get(&(Origin::Automatic, family, name));
        let mut chain: Vec<Node> = Vec::new();
        let mut next = own.copied().or_else(|| common(name));
        while let Some(style) = next.filter(|style| !chain.contains(style)) {
            chain.push(style);
            next = common(attr(style, "style:parent-style-name").unwrap_or_default());
        }
        chain
    }

    /// Whether a style hides its text; `None` when neither it nor its parents say.
    fn style_hides(&self, family: Family, name: &'a str) -> Option<bool> {
        self.chain(family, name).into_iter().find_map(|style| {
            let properties = find(style, ("style", "text-properties"), None);
            let display = attr(*properties.first()?, "text:display")?.trim();
            (!display.is_empty()).then_some(display == "none")
        })
    }

    fn marks(&self, family: Family, name: &'a str) -> Marks {
        let properties: Vec<Node> = self
            .chain(family, name)
            .into_iter()
            .filter_map(|style| {
                let lists = Some(("text", "list-style"));
                let found = find(style, ("style", "text-properties"), lists);
                found.first().copied()
            })
            .collect();
        let value = |key: &str| {
            let mut values = properties.iter().filter_map(|style| attr(*style, key));
            values.next().map(str::trim)
        };
        let drawn = |key: &str| value(key).map(|value| !matches!(value, "" | "none" | "normal"));
        let weight = value("fo:font-weight").unwrap_or_default();
        // "super", "sub" or a signed percentage; "0%" is the baseline.
        let raised = value("style:text-position").map(|position| {
            let first = position.split_whitespace().next().unwrap_or_default();
            let percent = first.trim_end_matches('%').parse::<f32>().unwrap_or(0.);
            if first.starts_with("super") || percent > 0. {
                Some(Raised::Above)
            } else if first.starts_with("sub") || percent < 0. {
                Some(Raised::Below)
            } else {
                None
            }
        });
        Marks {
            bold: matches!(weight, "bold" | "600" | "700" | "800" | "900"),
            italic: drawn("fo:font-style").unwrap_or(false),
            underline: drawn("style:text-underline-style"),
            strike: drawn("style:text-line-through-style"),
            raised,
        }
    }

    fn reserve(&mut self, size: usize) -> Result<(), Failure> {
        self.size += size;
        if self.size > MAX_HTML {
            return Err(Failure::RenderedTooLarge);
        }
        Ok(())
    }

    fn words(&mut self, text: &str, place: &Place, out: &mut String) -> Result<(), Failure> {
        if text.is_empty() || place.hidden {
            return Ok(());
        }
        let mut tags = Vec::new();
        match place.raised {
            Some(Raised::Above) => tags.push("sup"),
            Some(Raised::Below) => tags.push("sub"),
            None => {}
        }
        if place.underline {
            tags.push("u");
        }
        if place.strike {
            tags.push("s");
        }
        self.reserve(text.len() + 16)?;
        for tag in &tags {
            out.push_str(&format!("<{tag}>"));
        }
        escape(text, out);
        for tag in tags.iter().rev() {
            out.push_str(&format!("</{tag}>"));
        }
        Ok(())
    }

    fn children(
        &mut self,
        node: Node<'a, 'i>,
        place: &Place<'a>,
        out: &mut String,
    ) -> Result<(), Failure> {
        for child in node.children() {
            self.node(child, place, out)?;
        }
        Ok(())
    }

    /// `odfHtml`.
    fn node(
        &mut self,
        node: Node<'a, 'i>,
        place: &Place<'a>,
        out: &mut String,
    ) -> Result<(), Failure> {
        if node.is_text() {
            return self.words(node.text().unwrap_or_default(), place, out);
        }
        if !node.is_element() || self.is_left_out(node) {
            return Ok(());
        }
        match name(node) {
            ("text", "s") => self.words(&"\u{a0}".repeat(spaces(node)?), place, out),
            // Two em spaces are about as wide as a tab of eight columns.
            ("text", "tab") => self.words("\u{2003}\u{2003}", place, out),
            ("text", "line-break") if place.hidden => Ok(()),
            ("text", "line-break") => {
                out.push_str("<br>");
                self.reserve(4)
            }
            ("text", "page-number") if let Some(slide) = self.slide => {
                let number = text(node)?;
                let number = if number == "<number>" {
                    slide.to_string()
                } else {
                    number
                };
                self.words(&number, place, out)
            }
            ("text", "hidden-text") => match condition(node) {
                Some(true) => Ok(()),
                Some(false) if let Some(value) = attr(node, "text:string-value") => {
                    self.words(value, place, out)
                }
                _ => self.children(node, place, out),
            },
            ("text", "p" | "h") => self.paragraph(node, place, out),
            ("text", "span") => self.span(node, place, out),
            ("text", "note") => self.note(node, place, out),
            ("text", "list") => self.list(node, place, out),
            ("table", "table") if !place.in_cell => self.table(node, place, out),
            ("draw", "image") => {
                let path = attr(node, "xlink:href").unwrap_or_default();
                self.picture(path, place, out)
            }
            ("draw", local) => {
                let mut inner = place.clone();
                if local != "text-box" {
                    // A drawing drops the formatting of the text it is anchored in.
                    (inner.underline, inner.strike, inner.raised) = (false, false, None);
                    inner.list = Default::default();
                }
                let style = attr(node, "draw:style-name").map(|name| (Family::Graphic, name));
                let shown = attr(node, "presentation:style-name");
                let style = style.or(shown.map(|name| (Family::Presentation, name)));
                if let Some((family, name)) = style {
                    let marks = self.marks(family, name);
                    inner.underline = marks.underline.unwrap_or(false);
                    inner.strike = marks.strike.unwrap_or(false);
                    inner.raised = marks.raised.flatten();
                }
                if local == "frame" {
                    inner.alt = description(node)?;
                }
                self.children(node, &inner, out)
            }
            _ => {
                let mut inner = place.clone();
                inner.list = Default::default();
                self.children(node, &inner, out)
            }
        }
    }

    fn is_left_out(&self, node: Node) -> bool {
        let shown = attr(node, "drawooo:display").unwrap_or_default();
        let layer = attr(node, "draw:layer").unwrap_or_default();
        let hidden_section =
            attr(node, "text:display").is_some_and(|display| display.trim() == "none");
        matches!(
            name(node),
            ("office", "annotation" | "scripts")
                | ("presentation", "notes")
                | ("svg", "title" | "desc")
                | ("draw", "object" | "object-ole")
                | ("table", "covered-table-cell")
                | (
                    "text",
                    "tracked-changes"
                        | "table-of-content-source"
                        | "illustration-index-source"
                        | "table-index-source"
                        | "object-index-source"
                        | "user-index-source"
                        | "alphabetical-index-source"
                        | "bibliography-source"
                )
        ) || (name(node) == ("text", "section") && hidden_section)
            // Objects hidden on screen are "none", or "printer" when they still print.
            || matches!(shown.trim(), "none" | "printer")
            || self.hidden_layers.contains(layer)
    }

    fn picture(&mut self, path: &str, place: &Place, out: &mut String) -> Result<(), Failure> {
        let path = path.strip_prefix("./").unwrap_or(path);
        if place.hidden || !is_picture(path) || path.contains(':') || path.starts_with(['/', '.']) {
            return Ok(());
        }
        self.reserve(place.alt.len() + 40)?;
        let index = self.pictures.len();
        self.pictures.push(path.to_owned());
        out.push_str(&format!("<img src=\"picture:{index}\" alt=\""));
        escape(&place.alt, out);
        out.push_str("\">");
        Ok(())
    }

    /// The formatting of a paragraph or span on what is inside it.
    fn styled(&self, place: &Place<'a>, family: Family, name: &'a str) -> (Place<'a>, Marks) {
        let marks = self.marks(family, name);
        let mut inner = place.clone();
        inner.hidden = self.style_hides(family, name).unwrap_or(place.hidden);
        inner.underline = marks.underline.unwrap_or(place.underline);
        inner.strike = marks.strike.unwrap_or(place.strike);
        inner.raised = marks.raised.unwrap_or(place.raised);
        (inner, marks)
    }

    /// An element's children inside its marks. A frame's paragraphs keep their own style, so
    /// frames stand outside the marks of the text they are anchored in.
    fn marked(
        &mut self,
        node: Node<'a, 'i>,
        place: &Place<'a>,
        [bold, italic]: [bool; 2],
        out: &mut String,
    ) -> Result<(), Failure> {
        let (open, close) = match (bold, italic) {
            (true, true) => ("<strong><em>", "</em></strong>"),
            (true, false) => ("<strong>", "</strong>"),
            (false, true) => ("<em>", "</em>"),
            (false, false) => return self.children(node, place, out),
        };
        let mut run = String::new();
        let close_run = |run: &mut String, out: &mut String| {
            if !run.is_empty() {
                out.push_str(open);
                out.push_str(run);
                out.push_str(close);
                run.clear();
            }
        };
        let links = node.children().flat_map(|child| {
            let link = name(child) == ("text", "a");
            let inside = link.then(|| child.children().collect::<Vec<_>>());
            inside.unwrap_or_else(|| vec![child])
        });
        for child in links {
            self.reserve(24)?;
            let drawing = |node: Node| name(node).0 == "draw";
            let only_drawings = name(child) == ("text", "span")
                && child.has_children()
                && child.children().all(drawing);
            if drawing(child) || only_drawings {
                close_run(&mut run, out);
                self.node(child, place, out)?;
            } else {
                self.node(child, place, &mut run)?;
            }
        }
        close_run(&mut run, out);
        Ok(())
    }

    fn paragraph(
        &mut self,
        node: Node<'a, 'i>,
        place: &Place<'a>,
        out: &mut String,
    ) -> Result<(), Failure> {
        let fields = own_fields(node);
        if !fields.is_empty() && fields.iter().all(|field| condition(*field) == Some(true)) {
            return Ok(());
        }
        let style = attr(node, "text:style-name").unwrap_or_default();
        let (mut inner, marks) = self.styled(place, Family::Paragraph, style);
        inner.list = Default::default();
        let heading = name(node).1 == "h";
        let mut html = String::new();
        // A heading is bold as it is.
        self.marked(
            node,
            &inner,
            [marks.bold && !heading, marks.italic],
            &mut html,
        )?;
        if inner.hidden && html.is_empty() {
            return Ok(());
        }
        self.reserve(12)?;
        if place.in_cell {
            out.push_str(&html);
            out.push_str("<br>");
            return Ok(());
        }
        let level = attr(node, "text:outline-level").and_then(|level| level.parse::<u32>().ok());
        let tag = match level.filter(|level| heading && *level > 0) {
            Some(level) => format!("h{}", level.min(6)),
            None if heading => "h2".into(),
            None => "p".into(),
        };
        out.push_str(&format!("<{tag}>{html}</{tag}>"));
        Ok(())
    }

    fn span(
        &mut self,
        node: Node<'a, 'i>,
        place: &Place<'a>,
        out: &mut String,
    ) -> Result<(), Failure> {
        let style = attr(node, "text:style-name").unwrap_or_default();
        let (inner, marks) = self.styled(place, Family::Text, style);
        self.marked(node, &inner, [marks.bold, marks.italic], out)
    }

    /// The note's mark in the text, and the note itself for the end of the page.
    fn note(
        &mut self,
        node: Node<'a, 'i>,
        place: &Place<'a>,
        out: &mut String,
    ) -> Result<(), Failure> {
        if place.hidden {
            return Ok(());
        }
        let citation = find(node, ("text", "note-citation"), Some(("text", "note-body")));
        let mut mark = String::from("<sup>");
        for citation in citation {
            escape(&text(citation)?, &mut mark);
        }
        mark.push_str("</sup>");
        let mut html = String::new();
        if let Some(body) = find(node, ("text", "note-body"), None).first() {
            self.children(*body, &Place::default(), &mut html)?;
        }
        self.reserve(2 * mark.len())?;
        self.notes.push(match html.strip_prefix("<p>") {
            Some(rest) => format!("<p>{mark}{rest}"),
            None => format!("<p>{mark}</p>{html}"),
        });
        out.push_str(&mark);
        Ok(())
    }

    fn list(
        &mut self,
        node: Node<'a, 'i>,
        place: &Place<'a>,
        out: &mut String,
    ) -> Result<(), Failure> {
        let style = attr(node, "text:style-name").filter(|style| !style.is_empty());
        let list = (style.unwrap_or(place.list.0), place.list.1 + 1);
        let level = self.lists.get(list.0).and_then(|style| {
            style.children().find(|level| {
                name(*level) == ("text", "list-level-style-number")
                    && attr(*level, "text:level") == Some(list.1.to_string().as_str())
            })
        });
        let format = level.and_then(|level| attr(level, "style:num-format"));
        let numbered = level.filter(|_| format.is_some_and(|format| !format.is_empty()));
        // A list split by a paragraph goes on from the one it names, or the last of its kind.
        let key = format!("{}\n{}", list.0, list.1);
        let from = attr(node, "text:continue-list").or_else(|| {
            let goes_on = attr(node, "text:continue-numbering") == Some("true");
            goes_on.then_some(key.as_str())
        });
        let from = from.and_then(|from| self.ends.get(from)).copied();
        let start = from.map(|last| last + 1);
        let mut number = start
            .or_else(|| start_value(numbered.unwrap_or(node)))
            .unwrap_or(1);
        let mut inner = place.clone();
        inner.list = list;
        inner.in_numbered = numbered.is_some();
        let mut items = String::new();
        let first = number;
        for item in node.children().filter(Node::is_element) {
            if place.in_cell {
                let mut html = String::new();
                self.children(item, &inner, &mut html)?;
                let marker = match numbered {
                    Some(_) => format!("{number}. "),
                    None => "• ".into(),
                };
                number += 1;
                items.push_str(&marker);
                items.push_str(&html);
                continue;
            }
            let mut html = String::new();
            self.children(item, &inner, &mut html)?;
            // An item that only holds a deeper list has no marker of its own.
            let only_list = |child: Node| matches!(name(child), ("text", "list") | ("", _));
            if item.has_children() && item.children().all(only_list) {
                items.push_str(&html);
                continue;
            }
            number = start_value(item).unwrap_or(number) + 1;
            self.reserve(10)?;
            items.push_str(&format!("<li>{html}</li>"));
        }
        if numbered.is_some() {
            self.ends.insert(key, number - 1);
            if let Some(id) = attr(node, "xml:id") {
                self.ends.insert(id.to_owned(), number - 1);
            }
        }
        if place.in_cell {
            out.push_str(&items);
            return Ok(());
        }
        self.reserve(24)?;
        match numbered {
            Some(_) => out.push_str(&format!("<ol start=\"{first}\">{items}</ol>")),
            None => out.push_str(&format!("<ul>{items}</ul>")),
        }
        Ok(())
    }

    fn table(
        &mut self,
        node: Node<'a, 'i>,
        place: &Place<'a>,
        out: &mut String,
    ) -> Result<(), Failure> {
        let mut inner = place.clone();
        inner.in_cell = true;
        inner.list = Default::default();
        out.push_str("<table>");
        for row in find(node, ("table", "table-row"), None) {
            let mut cells = String::from("<tr>");
            for cell in row.children().filter(Node::is_element) {
                let mut html = String::new();
                match name(cell) {
                    ("table", "table-cell") => self.children(cell, &inner, &mut html)?,
                    ("table", "covered-table-cell") => {}
                    _ => continue,
                }
                let html = html.strip_suffix("<br>").unwrap_or(&html);
                let html = if html.is_empty() { "\u{a0}" } else { html };
                let count = attr(cell, "table:number-columns-repeated");
                let count = repeat(count, 1)?.min(MAX_COLUMNS) as usize;
                let html = format!("<td>{html}</td>");
                self.reserve(count * html.len())?;
                cells.push_str(&html.repeat(count));
            }
            cells.push_str("</tr>");
            let count = attr(row, "table:number-rows-repeated");
            let count = repeat(count, 1)?.min(MAX_ROWS) as usize;
            self.reserve(count * cells.len())?;
            out.push_str(&cells.repeat(count));
        }
        out.push_str("</table>");
        Ok(())
    }
}

/// `odfListStart`.
fn start_value(node: Node) -> Option<i64> {
    let start = attr(node, "text:start-value")?.trim().parse().ok()?;
    (0..=i64::from(i32::MAX)).contains(&start).then_some(start)
}

/// A frame's title and description.
fn description(frame: Node) -> Result<String, Failure> {
    let mut parts = Vec::new();
    for wanted in ["title", "desc"] {
        let part = frame
            .children()
            .find(|child| name(*child) == ("svg", wanted));
        let part = part.map(text).transpose()?.unwrap_or_default();
        if !part.trim().is_empty() {
            parts.push(part.trim().to_owned());
        }
    }
    Ok(parts.join(" "))
}

/// A frame or note anchored in a paragraph has its own, whose fields do not hide this one.
fn own_fields<'a, 'i>(node: Node<'a, 'i>) -> Vec<Node<'a, 'i>> {
    node.children()
        .flat_map(|child| match name(child) {
            ("text", "hidden-paragraph") => vec![child],
            ("text", "p" | "h") => Vec::new(),
            _ => own_fields(child),
        })
        .collect()
}

/// Whether a field hides its text. Writer works its condition out again when it opens a file, so
/// only a plain value can be decided here.
fn condition(field: Node) -> Option<bool> {
    let condition = attr(field, "text:condition").unwrap_or_default().trim();
    let condition = condition.strip_prefix("ooow:").unwrap_or(condition).trim();
    match condition.to_ascii_lowercase().as_str() {
        "" | "false" => Some(false),
        "true" => Some(true),
        value => value.parse::<f64>().ok().map(|value| value != 0.),
    }
}

/// Calc hides rows and columns that are collapsed or filtered.
fn is_shown(node: Node) -> bool {
    let visibility = attr(node, "table:visibility").unwrap_or_default();
    !matches!(visibility.trim(), "collapse" | "filter")
}

/// What a cell shows (`odsCellText`), without the text of drawings on it.
fn cell_text(cell: Node) -> Result<String, Failure> {
    fn paragraphs(node: Node, out: &mut Vec<String>) -> Result<(), Failure> {
        for child in node.children() {
            match name(child) {
                ("office", "annotation") | ("draw" | "", _) => {}
                ("text", "p") => {
                    let mut text = String::new();
                    without_drawings(child, &mut text)?;
                    out.push(text);
                }
                _ => paragraphs(child, out)?,
            }
        }
        Ok(())
    }
    fn without_drawings(node: Node, out: &mut String) -> Result<(), Failure> {
        for child in node.children() {
            match name(child) {
                ("draw", _) => {}
                ("text", "s" | "tab" | "line-break") | ("", _) => out.push_str(&text(child)?),
                ("office", "annotation") => {}
                _ => without_drawings(child, out)?,
            }
        }
        Ok(())
    }
    let mut found = Vec::new();
    paragraphs(cell, &mut found)?;
    let empty = found.iter().all(String::is_empty);
    Ok(if empty {
        String::new()
    } else {
        found.join("\n")
    })
}

fn cell_value(cell: Node) -> Result<String, Failure> {
    if name(cell) == ("table", "covered-table-cell") {
        return Ok(String::new());
    }
    let shown = cell_text(cell)?;
    // An empty paragraph is how Calc stores a value its number format hides.
    let blank = |child: Node| name(child) == ("text", "p") && !child.has_children();
    if !shown.is_empty() || cell.children().any(blank) {
        return Ok(shown);
    }
    let value = [
        "value",
        "date-value",
        "time-value",
        "boolean-value",
        "string-value",
    ]
    .iter()
    .filter_map(|key| attr(cell, &format!("office:{key}")))
    .find(|value| !value.is_empty());
    Ok(value.unwrap_or_default().to_owned())
}

fn sheets(root: Node) -> Result<Vec<Sheet>, Failure> {
    let tables = find(root, ("table", "table"), None);
    if tables.is_empty() || tables.len() > MAX_SHEETS {
        return Err(Failure::OdsSheetCount);
    }
    let hidden: HashSet<&str> = find(root, ("style", "style"), Some(("office", "body")))
        .into_iter()
        .filter(|style| attr(*style, "style:family") == Some("table"))
        .filter(|style| {
            let properties = find(*style, ("style", "table-properties"), None);
            let display = properties.first().and_then(|p| attr(*p, "table:display"));
            display.is_some_and(|display| display.trim() == "false")
        })
        .filter_map(|style| attr(style, "style:name"))
        .collect();
    let mut size = 0;
    let shown = |table: &&Node| {
        let style = attr(**table, "table:style-name").unwrap_or_default();
        !hidden.contains(style)
    };
    let sheets: Result<Vec<_>, _> = tables
        .iter()
        .filter(shown)
        .map(|table| sheet(*table, &mut size))
        .collect();
    let sheets = sheets?;
    if sheets.is_empty() {
        return Err(Failure::OdsSheetCount);
    }
    Ok(sheets)
}

/// The columns a preview shows and the runs it leaves out for want of room.
#[derive(Default)]
struct Columns {
    shown: Vec<u64>,
    left_out: Vec<(u64, u64)>,
    hides: bool,
}

impl Columns {
    fn of(table: Node) -> Result<Self, Failure> {
        let mut this = Self::default();
        let mut at = 0_u64;
        for column in find(table, ("table", "table-column"), None) {
            let end = at + repeat(attr(column, "table:number-columns-repeated"), 1)?;
            if is_shown(column) {
                this.add(at, end);
            } else {
                this.hides = true;
            }
            at = end;
        }
        this.add(at, u64::MAX);
        Ok(this)
    }

    fn add(&mut self, mut start: u64, end: u64) {
        while start < end && (self.shown.len() as u64) < MAX_COLUMNS {
            self.shown.push(start);
            start += 1;
        }
        if start < end {
            self.left_out.push((start, end));
        }
    }
}

fn sheet(table: Node, size: &mut usize) -> Result<Sheet, Failure> {
    let columns = Columns::of(table)?;
    let mut sheet = Sheet {
        name: attr(table, "table:name")
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned),
        rows: Vec::new(),
        columns: 0,
        truncated: false,
        row_numbers: None,
        column_numbers: None,
    };
    let mut numbers = Vec::new();
    let mut empty: Vec<u64> = Vec::new();
    let mut hides_rows = false;
    let mut at = 0_u64;
    for row in find(table, ("table", "table-row"), None) {
        let first = at;
        at += repeat(attr(row, "table:number-rows-repeated"), 1)?;
        if !is_shown(row) {
            hides_rows = true;
            continue;
        }
        let mut cells: Vec<String> = Vec::new();
        let mut column = 0_u64;
        for cell in row.children() {
            if !matches!(name(cell), ("table", "table-cell" | "covered-table-cell")) {
                continue;
            }
            let value = cell_value(cell)?;
            let end = column + repeat(attr(cell, "table:number-columns-repeated"), 1)?;
            let shows = |cells: &Vec<String>| {
                let next = columns.shown.get(cells.len());
                next.is_some_and(|next| *next < end)
            };
            if shows(&cells) && value.len() > MAX_CELL {
                return Err(Failure::OdsCellTooLarge);
            }
            while shows(&cells) {
                cells.push(value.clone());
            }
            let cut = |(from, to): &(u64, u64)| *from < end && *to > column;
            sheet.truncated |= !value.is_empty() && columns.left_out.iter().any(cut);
            column = end;
        }
        while cells.last().is_some_and(String::is_empty) {
            cells.pop();
        }
        let count = (at - first).min(MAX_ROWS + 1);
        if cells.is_empty() {
            let room = (MAX_ROWS as usize + 1).saturating_sub(empty.len());
            empty.extend((first..first + count).take(room));
            continue;
        }
        for number in empty.drain(..) {
            if sheet.rows.len() as u64 >= MAX_ROWS {
                break;
            }
            sheet.rows.push(Vec::new());
            numbers.push(number);
        }
        sheet.truncated |= sheet.rows.len() as u64 + count > MAX_ROWS;
        if sheet.rows.len() as u64 >= MAX_ROWS {
            break;
        }
        for number in first..first + count {
            if sheet.rows.len() as u64 >= MAX_ROWS {
                break;
            }
            *size += cells.iter().map(String::len).sum::<usize>();
            if *size > MAX_CELLS {
                return Err(Failure::OdsTooMuchText);
            }
            sheet.rows.push(cells.clone());
            numbers.push(number);
        }
    }
    sheet.columns = sheet.rows.iter().map(Vec::len).max().unwrap_or(0);
    sheet.row_numbers = hides_rows.then_some(numbers);
    sheet.column_numbers = columns.hides.then_some(columns.shown);
    Ok(sheet)
}

#[cfg(test)]
mod tests {
    use super::{pages, sheets};
    use crate::xml;

    const NAMES: &str = r#"xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0"
        xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0"
        xmlns:t="urn:oasis:names:tc:opendocument:xmlns:text:1.0"
        xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0"
        xmlns:draw="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0"
        xmlns:fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0"
        xmlns:xlink="http://www.w3.org/1999/xlink""#;

    fn part(inside: &str) -> String {
        format!("<office:document {NAMES}>{inside}</office:document>")
    }

    #[test]
    fn text_keeps_marks_numbers_notes_and_pictures() {
        let source = part(
            r#"<office:automatic-styles>
<style:style style:name="B" style:family="text"><style:text-properties fo:font-weight="bold"/></style:style>
<t:list-style style:name="L"><t:list-level-style-number t:level="1" style:num-format="1"/></t:list-style>
</office:automatic-styles><office:body><office:text>
<t:h t:outline-level="1">Title</t:h><t:p>a <t:span t:style-name="B">b&amp;<draw:frame><draw:image xlink:href="Pictures/1.png"/></draw:frame></t:span><t:s t:c="2"/><t:note><t:note-citation>1</t:note-citation><t:note-body><t:p>note</t:p></t:note-body></t:note></t:p>
<t:list t:style-name="L"><t:list-item><t:p>one</t:p></t:list-item></t:list>
<t:list t:style-name="L" t:continue-numbering="true"><t:list-item><t:p>two</t:p></t:list-item></t:list>
<table:table><table:table-row><table:table-cell><t:p>x</t:p><t:p>y</t:p></table:table-cell><table:table-cell table:number-columns-repeated="2"/></table:table-row></table:table>
</office:text></office:body>"#,
        );
        let document = xml::parse(&source).expect("XML");
        let (pages, pictures) = pages(document.root(), None, false).expect("pages");
        let expected = concat!(
            "<h1>Title</h1>",
            "<p>a <strong>b&amp;</strong><img src=\"picture:0\" alt=\"\">\u{a0}\u{a0}<sup>1</sup></p>",
            "<ol start=\"1\"><li><p>one</p></li></ol><ol start=\"2\"><li><p>two</p></li></ol>",
            "<table><tr><td>x<br>y</td><td>\u{a0}</td><td>\u{a0}</td></tr></table>",
            "<hr><p><sup>1</sup>note</p>"
        );
        let html: String = pages.iter().map(|page| page.pieces.concat()).collect();
        assert_eq!(html, expected);
        assert_eq!(pictures, ["Pictures/1.png"]);
    }

    #[test]
    fn sheets_expand_repeats_and_leave_hidden_rows_out() {
        let source = part(
            r#"<office:body><office:spreadsheet><table:table table:name="One">
<table:table-row><table:table-cell table:number-columns-repeated="2"><t:p>a</t:p></table:table-cell><table:table-cell table:number-columns-repeated="16382"/></table:table-row>
<table:table-row table:visibility="collapse"><table:table-cell><t:p>hidden</t:p></table:table-cell></table:table-row>
<table:table-row><table:table-cell office:value-type="float" office:value="1.5"/></table:table-row>
<table:table-row table:number-rows-repeated="1048573"><table:table-cell/></table:table-row>
</table:table></office:spreadsheet></office:body>"#,
        );
        let document = xml::parse(&source).expect("XML");
        let sheets = sheets(document.root()).expect("sheets");
        let [sheet] = sheets.as_slice() else {
            panic!("one sheet");
        };
        assert_eq!(sheet.rows, [vec!["a", "a"], vec!["1.5"]]);
        assert_eq!((sheet.columns, sheet.truncated), (2, false));
        assert_eq!(sheet.row_numbers, Some(vec![0, 2]));
    }
}
