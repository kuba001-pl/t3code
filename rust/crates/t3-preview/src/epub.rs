//! Ebooks (`epubPreview.ts`): their chapters as simple HTML with the text styles of the book's
//! own sheets, their pictures and their contents.

mod css;
mod tree;

use std::collections::{HashMap, HashSet};

use crate::archive::{Archive, MAX_BOOK_ENTRIES};
use crate::document::{escape, is_picture};
use crate::protocol::{Book, BookPlace, Chapter, Failure, Reply, Request};
use crate::{Answer, Document, Opened, image, xml};
use css::{Look, Sheets};
use tree::{Element, Node};

const MAX_CHAPTERS: usize = 4096;
const MAX_HTML: usize = 16 * 1024 * 1024;
const MAX_PICTURE: usize = 8 * 1024 * 1024;
const MAX_SHEET: usize = 1024 * 1024;
/// The widest a drawing is painted.
const MAX_DRAWING: f32 = 2048.;
/// Where a chapter is cut, so that only the parts on screen are laid out.
const PIECE: usize = 6 * 1024;

/// Elements whose content stands on its own lines without a look of its own.
const WRAPPERS: [&str; 20] = [
    "html",
    "body",
    "div",
    "section",
    "article",
    "aside",
    "main",
    "header",
    "footer",
    "nav",
    "address",
    "figure",
    "figcaption",
    "hgroup",
    "details",
    "summary",
    "fieldset",
    "form",
    "center",
    "epub:switch",
];
const OMITTED: [&str; 14] = [
    "head",
    "script",
    "style",
    "iframe",
    "embed",
    "template",
    "noscript",
    "audio",
    "video",
    "canvas",
    "select",
    "textarea",
    "math:annotation",
    "math:annotation-xml",
];

struct Source {
    path: String,
    mime: String,
    linear: bool,
}

enum Picture {
    File(String),
    Drawing(String),
}

pub struct Ebook {
    archive: Archive,
    chapters: Vec<Source>,
    index: HashMap<String, usize>,
    pictures: Vec<Picture>,
    fonts: &'static [&'static [u8]],
}

pub fn open(bytes: Vec<u8>, fonts: &'static [&'static [u8]]) -> Opened {
    let archive = Archive::package(bytes, MAX_BOOK_ENTRIES)?;
    if archive.is_locked() {
        let reply = Reply::Password { incorrect: false };
        return Ok((
            Box::new(Locked {
                archive: Some(archive),
                book: None,
                fonts,
            }),
            reply,
            Vec::new(),
        ));
    }
    let (book, reply) = Ebook::read(archive, fonts)?;
    Ok((Box::new(book), reply, Vec::new()))
}

/// A book that waits for its password.
struct Locked {
    archive: Option<Archive>,
    book: Option<Ebook>,
    fonts: &'static [&'static [u8]],
}

impl Document for Locked {
    fn answer(&mut self, request: Request) -> Answer {
        let Request::Unlock { password } = request else {
            let book = self.book.as_mut().ok_or(Failure::PreviewFailed)?;
            return book.answer(request);
        };
        let archive = self.archive.as_mut().ok_or(Failure::PreviewFailed)?;
        if !archive.unlock(password)? {
            return Ok((Reply::Password { incorrect: true }, Vec::new()));
        }
        let archive = self.archive.take().ok_or(Failure::PreviewFailed)?;
        let (book, reply) = Ebook::read(archive, self.fonts)?;
        self.book = Some(book);
        Ok((reply, Vec::new()))
    }
}

fn is_raster(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp"
    )
}

fn is_page(mime: &str) -> bool {
    matches!(
        mime,
        "application/xhtml+xml" | "text/html" | "image/svg+xml"
    ) || is_raster(mime)
}

/// `archivePath`: the path a link in `base` leads to.
fn archive_path(base: &str, href: &str) -> Option<String> {
    let scheme = href
        .split_once(':')
        .is_some_and(|(scheme, _)| scheme.bytes().all(|byte| byte.is_ascii_alphanumeric()));
    if scheme || href.starts_with(['/', '\\']) {
        return None;
    }
    let mut parts: Vec<&str> = base.split('/').collect();
    parts.pop();
    let href = decoded(href.split(['?', '#']).next().unwrap_or_default())?;
    for part in href.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// `decodeURIComponent`.
fn decoded(text: &str) -> Option<String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let digits = [char::from(bytes.next()?), char::from(bytes.next()?)];
        let [high, low] = digits.map(|digit| digit.to_digit(16));
        out.push((high? * 16 + low?) as u8);
    }
    String::from_utf8(out).ok()
}

/// `shortTitle`.
fn short_title(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let title: String = words.join(" ").chars().take(120).collect();
    Some(title).filter(|title| !title.is_empty())
}

fn local_path(archive: &Archive, base: &str, href: &str) -> Option<String> {
    let href = href.trim();
    let found = |path: Option<String>| path.filter(|path| archive.has(path));
    found(archive_path(base, href)).or_else(|| found(archive_path(base, &href.replace('%', "%25"))))
}

fn source(archive: &Archive, path: &str) -> Result<String, Failure> {
    let bytes = archive.file(path).ok_or(Failure::XmlInvalid)??;
    xml::decode(&bytes)
}

fn optional(archive: &Archive, path: &str) -> Option<Element> {
    tree::parse(&source(archive, path).ok()?).ok()
}

/// Protection other than the scrambling of a book's fonts needs a reader that knows it.
fn check_rights(archive: &Archive) -> Result<(), Failure> {
    if archive.has("META-INF/license.lcpl") {
        return Err(Failure::EpubDrm);
    }
    let Some(encryption) = optional(archive, "META-INF/encryption.xml") else {
        return Ok(());
    };
    let known = [
        "http://www.idpf.org/2008/embedding",
        "http://ns.adobe.com/pdf/enc#RC",
    ];
    for data in encryption.find("enc:EncryptedData") {
        let method = data.first("enc:EncryptionMethod");
        let algorithm = method.and_then(|method| method.attr("Algorithm"));
        if algorithm.is_some_and(|algorithm| !known.contains(&algorithm)) {
            return Err(Failure::EpubDrm);
        }
    }
    Ok(())
}

/// The chapter an item stands for: one in a format readers need not know names another to show
/// instead.
fn shown<'a>(
    manifest: &HashMap<&'a str, &'a Element>,
    path: impl Fn(&Element) -> Option<String>,
    mut id: Option<&'a str>,
) -> Option<(String, String)> {
    let mut seen = HashSet::new();
    loop {
        let item = manifest.get(id.filter(|id| seen.insert(*id))?)?;
        let mime = item.attr("media-type").unwrap_or_default();
        let mime = mime.trim().to_ascii_lowercase();
        if let Some(path) = path(item).filter(|_| is_page(&mime)) {
            return Some((path, mime));
        }
        id = item.attr("fallback");
    }
}

impl Ebook {
    fn read(archive: Archive, fonts: &'static [&'static [u8]]) -> Result<(Self, Reply), Failure> {
        check_rights(&archive)?;
        let no_package = Failure::EpubNoPackage;
        if !archive.has("META-INF/container.xml") {
            return Err(no_package);
        }
        let container = tree::parse(&source(&archive, "META-INF/container.xml")?)?;
        let rootfile = container.first("rootfile");
        let rootfile = rootfile.and_then(|file| file.attr("full-path"));
        let rootfile = local_path(&archive, "", rootfile.unwrap_or_default()).ok_or(no_package)?;
        let package = tree::parse(&source(&archive, &rootfile)?)?;
        let spine = package.first("spine").ok_or(Failure::EpubChapterCount)?;
        let refs = spine.find("itemref");
        if refs.is_empty() || refs.len() > MAX_CHAPTERS {
            return Err(Failure::EpubChapterCount);
        }
        let items = package.find("item");
        let manifest: HashMap<&str, &Element> = items
            .iter()
            .filter_map(|item| Some((item.attr("id")?, *item)))
            .collect();
        let path = |item: &Element| {
            let href = item.attr("href").unwrap_or_default();
            local_path(&archive, &rootfile, href)
        };
        let mut chapters = Vec::new();
        let mut index = HashMap::new();
        for entry in &refs {
            let Some((path, mime)) = shown(&manifest, path, entry.attr("idref")) else {
                continue;
            };
            index.entry(path.clone()).or_insert(chapters.len());
            chapters.push(Source {
                path,
                mime,
                linear: entry.attr("linear") != Some("no"),
            });
        }
        if chapters.is_empty() {
            return Err(Failure::EpubNoChapters);
        }
        let properties = |item: &Element| item.attr("properties").unwrap_or_default().to_owned();
        let nav = items.iter().find(|item| {
            properties(item)
                .split_whitespace()
                .any(|part| part == "nav")
        });
        let ncx = spine.attr("toc").and_then(|toc| manifest.get(toc));
        let sources = [
            nav.and_then(|item| path(item)).map(|path| (path, true)),
            ncx.and_then(|item| path(item)).map(|path| (path, false)),
        ];
        let rtl = spine.attr("page-progression-direction") == Some("rtl");
        let book = Self {
            archive,
            chapters,
            index,
            pictures: Vec::new(),
            fonts,
        };
        let contents = sources
            .into_iter()
            .flatten()
            .map(|(path, nav)| book.contents(&path, nav))
            .find(|contents| !contents.is_empty())
            .unwrap_or_default();
        let titles = |at: usize| {
            let place = contents.iter().find(|place| place.index == at)?;
            Some(place.title.clone())
        };
        let chapters: Vec<(Option<String>, bool)> = book
            .chapters
            .iter()
            .enumerate()
            .map(|(at, chapter)| (titles(at), chapter.linear))
            .collect();
        let first = chapters.iter().position(|(_, linear)| *linear);
        let reply = Reply::Book(Book {
            first: first.unwrap_or(0),
            rtl,
            chapters,
            contents,
        });
        Ok((book, reply))
    }

    /// The entries of the book's contents, from its navigation page or the older NCX file.
    fn contents(&self, path: &str, nav: bool) -> Vec<BookPlace> {
        let Some(root) = optional(&self.archive, path) else {
            return Vec::new();
        };
        let mut entries: Vec<(Option<&str>, Option<String>)> = Vec::new();
        if nav {
            let toc = root.find("nav").into_iter().find(|nav| {
                let kind = nav.attr("epub:type").unwrap_or_default();
                kind.split_whitespace().any(|kind| kind == "toc")
            });
            for link in toc.map(|toc| toc.find("a")).unwrap_or_default() {
                let label = short_title(link.attr("aria-label").unwrap_or_default())
                    .or_else(|| short_title(&link.text()))
                    .or_else(|| short_title(link.attr("title").unwrap_or_default()));
                entries.push((link.attr("href"), label));
            }
        } else if let Some(map) = root.first("navMap") {
            fn walk<'a>(
                element: &'a Element,
                entries: &mut Vec<(Option<&'a str>, Option<String>)>,
            ) {
                if element.name == "navPoint" {
                    let child = |name| element.elements().find(|child| child.name == name);
                    let label = child("navLabel").and_then(|label| short_title(&label.text()));
                    let target = child("content").and_then(|content| content.attr("src"));
                    entries.push((target, label));
                }
                for child in element.elements() {
                    walk(child, entries);
                }
            }
            walk(map, &mut entries);
        }
        let mut found: Vec<BookPlace> = Vec::new();
        let mut seen = HashSet::new();
        for (href, title) in entries {
            let place = href.and_then(|href| self.place(path, href, None));
            let (Some((index, anchor)), Some(title)) = (place, title) else {
                continue;
            };
            if found.len() < MAX_CHAPTERS && seen.insert((index, anchor.clone())) {
                found.push(BookPlace {
                    index,
                    anchor,
                    title,
                });
            }
        }
        found
    }

    /// The chapter and the name in it that a link leads to.
    fn place(
        &self,
        base: &str,
        href: &str,
        current: Option<usize>,
    ) -> Option<(usize, Option<String>)> {
        let (path, anchor) = match href.trim().split_once('#') {
            Some((path, anchor)) => (path, Some(anchor)),
            None => (href.trim(), None),
        };
        let index = if path.is_empty() || path.starts_with('?') {
            current.or_else(|| self.index.get(base).copied())?
        } else {
            *self.index.get(&local_path(&self.archive, base, path)?)?
        };
        let anchor = anchor.filter(|anchor| !anchor.is_empty());
        let anchor = anchor.map(|anchor| decoded(anchor).unwrap_or_else(|| anchor.to_owned()));
        Some((index, anchor))
    }

    fn chapter(&mut self, index: usize) -> Result<Chapter, Failure> {
        let chapter = self.chapters.get(index).ok_or(Failure::EpubNoChapters)?;
        let (path, mime) = (chapter.path.clone(), chapter.mime.clone());
        if is_raster(&mime) || mime == "image/svg+xml" {
            return Ok(Chapter {
                picture: Some(self.picture(Picture::File(path))),
                ..Chapter::default()
            });
        }
        let source = source(&self.archive, &path)?;
        let root = if mime == "text/html" {
            tree::parse_soup(&source)?
        } else {
            match tree::parse(&source) {
                Err(Failure::XmlInvalid) => tree::parse_soup(&source)?,
                parsed => parsed?,
            }
        };
        let html = root.first("html").unwrap_or(&root);
        let mut sheets = Sheets::default();
        let mut styled = false;
        let mut left = MAX_SHEET;
        for element in root.find("link").into_iter().chain(root.find("style")) {
            let css = if element.name == "link" {
                let rel = element.attr("rel").unwrap_or_default().to_ascii_lowercase();
                let sheet = rel.split_whitespace().any(|rel| rel == "stylesheet");
                let href = element.attr("href").filter(|_| sheet);
                let file = href.and_then(|href| local_path(&self.archive, &path, href));
                file.and_then(|file| self.archive.file(&file)?.ok())
                    .map(|css| String::from_utf8_lossy(&css).into_owned())
            } else {
                Some(element.text())
            };
            if let Some(css) = css.filter(|css| !css.trim().is_empty() && css.len() <= left) {
                left -= css.len();
                styled = true;
                sheets.add(&css);
            }
        }
        let body = html.elements().find(|child| child.name == "body");
        let title = html
            .elements()
            .find(|child| child.name == "head")
            .map(|head| head.find("title"))
            .unwrap_or_default()
            .into_iter()
            .chain(body.unwrap_or(&root).find("h1"))
            .find_map(|heading| short_title(&heading.text()));
        let mut writer = Writer {
            book: self,
            index,
            path: &path,
            sheets: &sheets,
            blocks: Vec::new(),
            line: String::new(),
            names: Vec::new(),
            size: 0,
        };
        let content = body.unwrap_or(html);
        let looks = Looks::default().with(sheets.look(content));
        writer.content(&content.children, &looks)?;
        writer.end_line(&looks);
        let blocks = std::mem::take(&mut writer.blocks);
        let last = std::mem::take(&mut writer.names);
        let (pieces, anchors) = pieces(blocks, last);
        // A cover is one picture and nothing else.
        let cover = match pieces.as_slice() {
            [only] => cover(only),
            _ => None,
        };
        Ok(Chapter {
            title,
            pieces: if cover.is_some() { Vec::new() } else { pieces },
            anchors,
            styled,
            picture: cover,
        })
    }

    fn picture(&mut self, picture: Picture) -> usize {
        let same = |known: &Picture| match (known, &picture) {
            (Picture::File(known), Picture::File(path)) => known == path,
            _ => false,
        };
        self.pictures.iter().position(same).unwrap_or_else(|| {
            self.pictures.push(picture);
            self.pictures.len() - 1
        })
    }

    fn pixels(&self, index: usize) -> Answer {
        let failed = || Failure::ImageDecodeFailed;
        let (name, bytes) = match self.pictures.get(index).ok_or_else(failed)? {
            Picture::File(path) => {
                let bytes = self.archive.file(path).ok_or_else(failed)??;
                (path.as_str(), bytes)
            }
            Picture::Drawing(source) => ("drawing.svg", source.clone().into_bytes()),
        };
        if bytes.len() > MAX_PICTURE {
            return Err(failed());
        }
        match image::open(name, bytes, self.fonts)? {
            (mut drawing, Reply::Drawing { width, .. }, _) => drawing.answer(Request::Draw {
                width: width.clamp(1., MAX_DRAWING) as u32,
            }),
            (_, reply, pixels) => Ok((reply, pixels)),
        }
    }
}

/// A drawing that only holds a picture, as most books write their cover.
fn cover(piece: &str) -> Option<usize> {
    let (_, index) = piece.split_once("<img data-cover src=\"picture:")?;
    let alone = piece.matches("<img").count() == 1 && strip_tags(piece).trim().is_empty();
    let (index, _) = index.split_once('"').filter(|_| alone)?;
    index.parse().ok()
}

struct Block {
    html: String,
    names: Vec<String>,
}

/// The blocks joined up to a readable size. One that a link leads to begins a piece.
fn pieces(blocks: Vec<Block>, last: Vec<String>) -> (Vec<String>, Vec<(String, usize)>) {
    let mut pieces: Vec<String> = Vec::new();
    let mut anchors = Vec::new();
    for block in blocks {
        let named = !block.names.is_empty();
        match pieces.last_mut() {
            Some(piece) if !named && piece.len() + block.html.len() <= PIECE => {
                piece.push_str(&block.html);
            }
            _ => pieces.push(block.html),
        }
        let at = pieces.len() - 1;
        anchors.extend(block.names.into_iter().map(|name| (name, at)));
    }
    let end = pieces.len().saturating_sub(1);
    anchors.extend(last.into_iter().map(|name| (name, end)));
    (pieces, anchors)
}

/// How the text at a place looks.
#[derive(Clone, Default)]
struct Looks {
    marks: Vec<&'static str>,
    align: Option<&'static str>,
    hidden: bool,
}

impl Looks {
    fn mark(&mut self, tag: &'static str, on: Option<bool>) {
        match on {
            Some(true) if !self.marks.contains(&tag) => self.marks.push(tag),
            Some(false) => self.marks.retain(|mark| *mark != tag),
            _ => {}
        }
    }

    fn with(&self, look: Look) -> Self {
        let mut looks = self.clone();
        looks.mark("em", look.italic);
        looks.mark("strong", look.bold);
        // A line under or through text goes on through everything inside.
        looks.mark("u", look.underline.filter(|on| *on));
        looks.mark("s", look.strike.filter(|on| *on));
        if let Some(raised) = look.raised {
            looks.mark("sup", raised.filter(|up| *up));
            looks.mark("sub", raised.map(|up| !up).filter(|down| *down));
        }
        looks.align = look.align.or(looks.align);
        looks.hidden |= look.hidden == Some(true);
        looks
    }

    fn of(&self, element: &Element, sheets: &Sheets) -> Self {
        let mut looks = self.clone();
        let tag = match element.name.as_str() {
            "em" | "i" | "cite" | "dfn" | "var" => Some("em"),
            "strong" | "b" | "th" => Some("strong"),
            "u" | "ins" => Some("u"),
            "s" | "del" | "strike" => Some("s"),
            "sup" => Some("sup"),
            "sub" => Some("sub"),
            "code" | "kbd" | "samp" | "tt" => Some("code"),
            _ => None,
        };
        if let Some(tag) = tag {
            looks.mark(tag, Some(true));
        }
        if element.name == "center" {
            looks.align = Some("center");
        }
        let authored = match element.attr("align") {
            Some("center") => Some("center"),
            Some("right") => Some("right"),
            _ => None,
        };
        looks.align = authored.or(looks.align);
        looks.hidden |= element.attr("hidden").is_some();
        looks.with(sheets.look(element))
    }
}

/// Writes a chapter's blocks.
struct Writer<'a> {
    book: &'a mut Ebook,
    index: usize,
    path: &'a str,
    sheets: &'a Sheets,
    blocks: Vec<Block>,
    /// Text that stands beside blocks and becomes a paragraph of its own.
    line: String,
    /// Names met since the last block ended.
    names: Vec<String>,
    size: usize,
}

impl Writer<'_> {
    fn push(&mut self, html: String) -> Result<(), Failure> {
        self.size += html.len();
        if self.size > MAX_HTML {
            return Err(Failure::RenderedTooLarge);
        }
        let names = std::mem::take(&mut self.names);
        self.blocks.push(Block { html, names });
        Ok(())
    }

    fn end_line(&mut self, looks: &Looks) {
        let line = std::mem::take(&mut self.line);
        let text = line.contains("<img") || !strip_tags(&line).trim().is_empty();
        if text {
            let names = std::mem::take(&mut self.names);
            let align = align(looks);
            self.blocks.push(Block {
                html: format!("<p{align}>{line}</p>"),
                names,
            });
        }
    }

    fn name(&mut self, element: &Element) {
        let id = element.attr("id");
        let name = element.attr("name").filter(|_| element.name == "a");
        self.names.extend(id.or(name).map(str::to_owned));
    }

    /// Blocks, and the text between them.
    fn content(&mut self, nodes: &[Node], looks: &Looks) -> Result<(), Failure> {
        for node in nodes {
            let element = match node {
                Node::Text(text) => {
                    self.line.push_str(&marked(text, looks));
                    continue;
                }
                Node::Element(element) => element,
            };
            let name = element.name.as_str();
            if OMITTED.contains(&name) {
                continue;
            }
            let within = looks.of(element, self.sheets);
            if within.hidden {
                continue;
            }
            if WRAPPERS.contains(&name) {
                self.end_line(looks);
                self.name(element);
                match switched(element) {
                    Some(case) => self.content(&case.children, &within)?,
                    None => self.content(&element.children, &within)?,
                }
                self.end_line(&within);
                continue;
            }
            let block = matches!(
                name,
                "p" | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "ul"
                    | "ol"
                    | "dl"
                    | "table"
                    | "blockquote"
                    | "pre"
                    | "hr"
            );
            if !block {
                self.inline(element, &within)?;
                continue;
            }
            self.end_line(looks);
            self.name(element);
            let html = self.block(element, &within)?;
            if !html.is_empty() {
                self.push(html)?;
            }
        }
        Ok(())
    }

    /// The blocks of an element that holds some, as one.
    fn inside(&mut self, nodes: &[Node], looks: &Looks) -> Result<String, Failure> {
        let blocks = std::mem::take(&mut self.blocks);
        let line = std::mem::take(&mut self.line);
        let names = std::mem::take(&mut self.names);
        let written = self.content(nodes, looks);
        self.end_line(looks);
        let inner = std::mem::replace(&mut self.blocks, blocks);
        let mut found = std::mem::replace(&mut self.names, names);
        self.line = line;
        written?;
        let mut html = String::new();
        for block in inner {
            html.push_str(&block.html);
            self.names.extend(block.names);
        }
        self.names.append(&mut found);
        Ok(html)
    }

    /// The text of an element, without blocks.
    fn text(&mut self, nodes: &[Node], looks: &Looks) -> Result<String, Failure> {
        let line = std::mem::take(&mut self.line);
        for node in nodes {
            match node {
                Node::Text(text) => self.line.push_str(&marked(text, looks)),
                Node::Element(element) if OMITTED.contains(&element.name.as_str()) => {}
                Node::Element(element) => {
                    let within = looks.of(element, self.sheets);
                    if !within.hidden {
                        self.inline(element, &within)?;
                    }
                }
            }
        }
        Ok(std::mem::replace(&mut self.line, line))
    }

    fn block(&mut self, element: &Element, looks: &Looks) -> Result<String, Failure> {
        let align = align(looks);
        Ok(match element.name.as_str() {
            "hr" => "<hr>".into(),
            "pre" => format!("<pre>{}</pre>", escaped(&element.text())),
            "blockquote" => {
                let inner = self.inside(&element.children, looks)?;
                format!("<blockquote>{inner}</blockquote>")
            }
            name @ ("ul" | "ol") => {
                let mut html = format!("<{name}");
                if let Some(start) = element.attr("start").and_then(|n| n.parse::<i32>().ok()) {
                    html.push_str(&format!(" start=\"{start}\""));
                }
                html.push('>');
                for item in element.elements() {
                    self.name(item);
                    let within = looks.of(item, self.sheets);
                    let inner = self.inside(&item.children, &within)?;
                    html.push_str(&format!("<li>{inner}</li>"));
                }
                format!("{html}</{name}>")
            }
            "dl" => {
                let mut html = String::from("<dl>");
                for item in element.elements() {
                    let tag = if item.name == "dt" { "dt" } else { "dd" };
                    self.name(item);
                    let within = looks.of(item, self.sheets);
                    let inner = self.inside(&item.children, &within)?;
                    html.push_str(&format!("<{tag}>{inner}</{tag}>"));
                }
                format!("{html}</dl>")
            }
            "table" => {
                let mut html = String::new();
                for caption in element.elements().filter(|child| child.name == "caption") {
                    let text = self.text(&caption.children, looks)?;
                    html.push_str(&format!("<p align=\"center\">{text}</p>"));
                }
                html.push_str("<table>");
                for row in element.find("tr") {
                    html.push_str("<tr>");
                    for cell in row.elements() {
                        self.name(cell);
                        let within = looks.of(cell, self.sheets);
                        let text = self.text(&cell.children, &within)?;
                        html.push_str(&format!("<td>{text}</td>"));
                    }
                    html.push_str("</tr>");
                }
                format!("{html}</table>")
            }
            name => {
                let text = self.text(&element.children, looks)?;
                if !text.contains("<img") && strip_tags(&text).trim().is_empty() {
                    return Ok(String::new());
                }
                format!("<{name}{align}>{text}</{name}>")
            }
        })
    }

    /// An element within a line.
    fn inline(&mut self, element: &Element, looks: &Looks) -> Result<(), Failure> {
        self.name(element);
        match element.name.as_str() {
            "br" => self.line.push_str("<br>"),
            "img" => {
                let source = element.attr("src").unwrap_or_default();
                let picture = self.image(source);
                let html = image_html(picture, element, false);
                self.line.push_str(&html);
            }
            "svg:svg" => {
                let images = element.find("svg:image");
                let shapes = element.elements().any(|child| {
                    !matches!(child.name.as_str(), "svg:image" | "svg:title" | "svg:desc")
                });
                if let ([only], false) = (images.as_slice(), shapes) {
                    let href = only.attr("xlink:href").or_else(|| only.attr("href"));
                    let picture = self.image(href.unwrap_or_default());
                    self.line.push_str(&image_html(picture, element, true));
                } else {
                    let mut source = String::new();
                    drawing(element, true, &mut source);
                    let picture = self.book.picture(Picture::Drawing(source));
                    self.line
                        .push_str(&image_html(Some(picture), element, false));
                }
            }
            "a" => {
                let href = element.attr("href").unwrap_or_default();
                let target = match self.book.place(self.path, href, Some(self.index)) {
                    Some((index, anchor)) => {
                        let anchor = anchor.unwrap_or_default();
                        Some(format!("chapter:{index}#{anchor}"))
                    }
                    None => Some(href.to_owned()).filter(|href| {
                        let href = href.to_ascii_lowercase();
                        ["http://", "https://", "mailto:"]
                            .iter()
                            .any(|scheme| href.starts_with(scheme))
                    }),
                };
                let text = self.text(&element.children, looks)?;
                match target.filter(|_| !text.is_empty()) {
                    Some(target) => {
                        let target = escaped(&target);
                        self.line
                            .push_str(&format!("<a href=\"{target}\">{text}</a>"));
                    }
                    None => self.line.push_str(&text),
                }
            }
            "q" => {
                let text = self.text(&element.children, looks)?;
                self.line.push_str(&format!("\u{201c}{text}\u{201d}"));
            }
            _ => {
                let nodes = switched(element).map_or(&element.children, |case| &case.children);
                let text = self.text(nodes, looks)?;
                self.line.push_str(&text);
                // A block within a line still ends it.
                if WRAPPERS.contains(&element.name.as_str()) || element.name == "p" {
                    self.line.push_str("<br>");
                }
            }
        }
        Ok(())
    }

    fn image(&mut self, href: &str) -> Option<usize> {
        let path = local_path(&self.book.archive, self.path, href)?;
        let known = is_picture(&path) || path.to_ascii_lowercase().ends_with(".svg");
        known.then(|| self.book.picture(Picture::File(path)))
    }
}

/// `switchBranch`: the case of an `epub:switch` that is shown.
fn switched(element: &Element) -> Option<&Element> {
    if element.name != "epub:switch" {
        return None;
    }
    let known = [
        "http://www.w3.org/1998/Math/MathML",
        "http://www.w3.org/2000/svg",
    ];
    element
        .elements()
        .find(|child| {
            let needs = child.attr("required-namespace").unwrap_or_default();
            child.name == "epub:case" && known.contains(&needs.trim())
        })
        .or_else(|| {
            element
                .elements()
                .find(|child| child.name == "epub:default")
        })
}

fn image_html(picture: Option<usize>, element: &Element, cover: bool) -> String {
    let alt = escaped(element.attr("alt").unwrap_or_default());
    let Some(picture) = picture else {
        return alt;
    };
    let mark = if cover { " data-cover" } else { "" };
    let mut html = format!("<img{mark} src=\"picture:{picture}\" alt=\"{alt}\"");
    for side in ["width", "height"] {
        let length = element.attr(side).map(|side| side.trim_end_matches("px"));
        let length = length.and_then(|side| side.parse::<f32>().ok());
        if let Some(length) = length.filter(|length| (1. ..=8192.).contains(length)) {
            html.push_str(&format!(" {side}=\"{length}\""));
        }
    }
    html.push('>');
    html
}

/// A drawing as a file of its own.
fn drawing(element: &Element, outer: bool, out: &mut String) {
    let Some(name) = element.name.strip_prefix("svg:") else {
        return;
    };
    out.push('<');
    out.push_str(name);
    if outer {
        out.push_str(
            " xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\"",
        );
    }
    for (name, value) in &element.attrs {
        let own = !name.contains(':') || name.starts_with("xlink:") || name.starts_with("xml:");
        if own {
            out.push_str(&format!(" {name}=\"{}\"", escaped(value)));
        }
    }
    out.push('>');
    for child in &element.children {
        match child {
            Node::Text(text) => escape(text, out),
            Node::Element(child) => drawing(child, false, out),
        }
    }
    out.push_str(&format!("</{name}>"));
}

fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    escape(text, &mut out);
    out
}

fn align(looks: &Looks) -> String {
    let align = looks.align.filter(|align| *align != "left");
    align.map_or_else(String::new, |align| format!(" align=\"{align}\""))
}

/// Text within the marks of its look.
fn marked(text: &str, looks: &Looks) -> String {
    if looks.hidden {
        return String::new();
    }
    let mut html = escaped(text);
    if !text.trim().is_empty() {
        for mark in &looks.marks {
            html = format!("<{mark}>{html}</{mark}>");
        }
    }
    html
}

fn strip_tags(html: &str) -> String {
    let mut out = String::new();
    let mut tag = false;
    for char in html.chars() {
        match char {
            '<' => tag = true,
            '>' if tag => tag = false,
            char if !tag => out.push(char),
            _ => {}
        }
    }
    out
}

impl Document for Ebook {
    fn answer(&mut self, request: Request) -> Answer {
        match request {
            Request::Chapter { index } => {
                let chapter = self.chapter(index)?;
                Ok((Reply::Chapter(chapter), Vec::new()))
            }
            Request::Image { index } => self.pixels(index),
            _ => Err(Failure::PreviewFailed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTAINER: &str = r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="O/b.opf"/></rootfiles></container>"#;
    const PACKAGE: &str = r#"<package xmlns="http://www.idpf.org/2007/opf"><manifest>
<item id="n" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
<item id="c" href="cover.xhtml" media-type="application/xhtml+xml"/>
<item id="1" href="one.xhtml" media-type="application/xhtml+xml"/>
</manifest><spine toc="n"><itemref idref="c" linear="no"/><itemref idref="1"/></spine></package>"#;
    const NCX: &str = r#"<!DOCTYPE ncx PUBLIC "-//NISO//DTD ncx 2005-1//EN" "ncx.dtd"><ncx xmlns="http://www.daisy.org/z3986/2005/ncx/"><navMap>
<navPoint><navLabel><text>One</text></navLabel><content src="one.xhtml#a%20b"/></navPoint></navMap></ncx>"#;
    const COVER: &str = r#"<html xmlns="http://www.w3.org/1999/xhtml"><body><div><svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"><image xlink:href="c.png"/></svg></div></body></html>"#;
    const ONE: &str = r##"<!DOCTYPE html><html xmlns="http://www.w3.org/1999/xhtml"><head><link rel="stylesheet" href="b.css"/></head><body>
<div class="part"><h1>First&nbsp;part</h1><p class="lead">It <span class="em">was</span> <a href="cover.xhtml">there</a><script>x()</script></p></div>
<p id="a b" onclick="x()">Loose <b>end</b><img src="../c.png"/></p><p class="gone">no</p></body></html>"##;

    fn book(parts: &[(&str, &str)]) -> Result<(Ebook, Reply), Failure> {
        Ebook::read(Archive::of(parts), &[])
    }

    #[test]
    fn chapters_keep_the_book_s_own_text_styles_and_places() {
        let parts = [
            ("META-INF/container.xml", CONTAINER),
            ("O/b.opf", PACKAGE),
            ("O/toc.ncx", NCX),
            ("O/cover.xhtml", COVER),
            ("O/one.xhtml", ONE),
            ("O/c.png", ""),
            ("c.png", ""),
            (
                "O/b.css",
                "/* p{} */ @media print{p{display:none}} .em,.x{font-style:italic} p.lead{text-align:center} .gone{display:none}",
            ),
        ];
        let (mut book, reply) = book(&parts).expect("a book");
        let Reply::Book(shown) = reply else {
            panic!("no book");
        };
        assert_eq!((shown.first, shown.rtl), (1, false));
        assert_eq!(shown.contents[0].anchor.as_deref(), Some("a b"));
        assert_eq!(shown.chapters[1], (Some("One".into()), true));
        let cover = book.chapter(0).expect("a cover");
        assert_eq!((cover.picture, cover.pieces.len()), (Some(0), 0));
        let one = book.chapter(1).expect("a chapter");
        assert_eq!(one.anchors, [("a b".to_owned(), 1)]);
        assert_eq!(
            one.pieces,
            [
                "<h1>First\u{a0}part</h1><p align=\"center\">It <em>was</em> <a href=\"chapter:0#\">there</a></p>",
                "<p>Loose <strong>end</strong><img src=\"picture:1\" alt=\"\"></p>",
            ]
        );
    }

    #[test]
    fn protected_and_empty_books_say_why() {
        let locked = [("META-INF/license.lcpl", "{}")];
        assert_eq!(book(&locked).err(), Some(Failure::EpubDrm));
        assert_eq!(book(&[]).err(), Some(Failure::EpubNoPackage));
        let parts = [
            ("META-INF/container.xml", CONTAINER),
            (
                "O/b.opf",
                r#"<package xmlns="http://www.idpf.org/2007/opf"><spine/></package>"#,
            ),
        ];
        assert_eq!(book(&parts).err(), Some(Failure::EpubChapterCount));
    }
}
